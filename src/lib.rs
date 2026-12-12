#![recursion_limit = "256"]

mod inbound;
mod render;

use std::{env, sync::Arc, time::Duration};

use anyhow::{Context, Result, anyhow, ensure};
use feno_plugin_sdk::{
    async_trait,
    chat::{
        AckInputArgs, AckResult, ChatInboundEmitter, FenoChatPlugin, FinishRunArgs,
        MessageIdResult, PromptApprovalArgs, UpsertStatusArgs, UpsertStatusResult,
    },
};
use matrix_sdk::{
    Client, Room, SessionMeta, SessionTokens,
    authentication::matrix::MatrixSession,
    config::{RequestConfig, SyncSettings, SyncToken},
    ruma::{
        EventId, OwnedDeviceId, OwnedEventId, OwnedTransactionId, OwnedUserId, RoomId, UserId,
        api::{
            client::{filter::FilterDefinition, sync::sync_events::v3::Filter},
            error::ErrorKind,
        },
    },
};
use reqwest::Url;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::OnceCell;

const SYNC_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub struct Matrix {
    client: Client,
    own_user: OwnedUserId,
    initial_token: Arc<OnceCell<String>>,
    #[cfg(feature = "e2ee")]
    _crypto_lock: Arc<std::fs::File>,
}

#[derive(Deserialize)]
struct WhoAmI {
    user_id: OwnedUserId,
    device_id: Option<OwnedDeviceId>,
}

impl Matrix {
    pub async fn from_env() -> Result<Self> {
        Self::connect(
            &required_env("MATRIX_HOMESERVER_URL")?,
            &required_env("MATRIX_USER_ID")?,
            &required_env("MATRIX_ACCESS_TOKEN")?,
            #[cfg(feature = "e2ee")]
            &crypto::data_directory()?,
        )
        .await
    }

    pub async fn connect(
        homeserver: &str,
        user_id: &str,
        access_token: &str,
        #[cfg(feature = "e2ee")] crypto_directory: &std::path::Path,
    ) -> Result<Self> {
        let own_user = UserId::parse(user_id).context("invalid MATRIX_USER_ID")?;
        let mut homeserver = Url::parse(homeserver).context("invalid MATRIX_HOMESERVER_URL")?;
        ensure!(
            matches!(homeserver.scheme(), "https" | "http")
                && homeserver.host().is_some()
                && homeserver.username().is_empty()
                && homeserver.password().is_none()
                && homeserver.query().is_none()
                && homeserver.fragment().is_none(),
            "MATRIX_HOMESERVER_URL must be an HTTP(S) URL without credentials, query, or fragment"
        );
        if !homeserver.path().ends_with('/') {
            homeserver.set_path(&format!("{}/", homeserver.path()));
        }
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(60))
            .build()?;
        // A token's real device ID is required to restore the correct Olm identity.
        let response = http
            .get(homeserver.join("_matrix/client/v3/account/whoami")?)
            .bearer_auth(access_token)
            .send()
            .await
            .map_err(|_| anyhow!("Matrix whoami request failed"))?;
        ensure!(
            response.status().is_success(),
            "Matrix whoami returned HTTP {}",
            response.status()
        );
        let mut response = response;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.context("reading Matrix whoami")? {
            ensure!(
                body.len() + chunk.len() <= 8192,
                "Matrix whoami response too large"
            );
            body.extend_from_slice(&chunk);
        }
        let identity: WhoAmI =
            serde_json::from_slice(&body).context("invalid Matrix whoami response")?;
        ensure!(
            identity.user_id == own_user,
            "Matrix token does not belong to MATRIX_USER_ID"
        );
        #[cfg(feature = "e2ee")]
        ensure!(
            identity.device_id.is_some(),
            "E2EE requires a device-bound Matrix access token"
        );
        let device_id = identity.device_id.unwrap_or_else(|| "FENO".into());

        let builder = Client::builder()
            .homeserver_url(homeserver.clone())
            .http_client(http)
            .request_config(RequestConfig::default().retry_limit(2));
        #[cfg(feature = "e2ee")]
        let (builder, crypto_lock) = {
            let (store, lock) = crypto::store(
                crypto_directory,
                homeserver.as_str(),
                own_user.as_str(),
                device_id.as_str(),
            )
            .await?;
            (builder.store_config(store), lock)
        };
        let client = builder.build().await.context("building Matrix client")?;
        client
            .restore_session(MatrixSession {
                meta: SessionMeta {
                    user_id: own_user.clone(),
                    device_id,
                },
                tokens: SessionTokens {
                    access_token: access_token.into(),
                    refresh_token: None,
                },
            })
            .await
            .map_err(|_| anyhow!("restoring Matrix session failed"))?;
        Ok(Self {
            client,
            own_user,
            initial_token: Arc::new(OnceCell::new()),
            #[cfg(feature = "e2ee")]
            _crypto_lock: Arc::new(crypto_lock),
        })
    }

    async fn bootstrap(&self) -> Result<&str> {
        let token = self
            .initial_token
            .get_or_try_init(|| async {
                let mut filter = FilterDefinition::default();
                filter.room.timeline.limit = Some(1u32.into());
                self.client
                    .sync_once(
                        SyncSettings::new()
                            .token(SyncToken::NoToken)
                            .filter(Filter::FilterDefinition(filter))
                            .timeout(Duration::ZERO),
                    )
                    .await
                    .map(|batch| batch.next_batch)
            })
            .await
            .context("initial Matrix sync failed")?;
        Ok(token)
    }

    async fn room(&self, id: &str) -> Result<Room> {
        let id = RoomId::parse(id).context("invalid Matrix channel_id (expected a room ID)")?;
        self.bootstrap().await?;
        self.client
            .get_room(&id)
            .ok_or_else(|| anyhow!("Matrix room is unknown; join it with the bot account first"))
    }
}

fn required_env(name: &str) -> Result<String> {
    env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| anyhow!("{name} is required"))
}

fn event_id(id: &str) -> Result<OwnedEventId> {
    EventId::parse(id).context("invalid Matrix event ID")
}

fn stable_id(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    format!("feno-{:x}", hash.finalize())
}

async fn send(
    room: &Room,
    event_type: &str,
    content: Value,
    identity: Option<&[&str]>,
) -> Result<OwnedEventId> {
    #[cfg(not(feature = "e2ee"))]
    {
        let state = room
            .latest_encryption_state()
            .await
            .context("checking Matrix room encryption")?;
        ensure!(
            matches!(state, matrix_sdk::EncryptionState::NotEncrypted),
            "Matrix room requires a build with the e2ee feature"
        );
    }
    let mut send = room.send_raw(event_type, content);
    if let Some(parts) = identity {
        let transaction: OwnedTransactionId = stable_id(parts).into();
        send = send.with_transaction_id(&transaction);
    }
    Ok(send
        .await
        .context("sending Matrix event")?
        .response
        .event_id)
}

async fn react(room: &Room, target: &EventId, key: &str) -> Result<()> {
    let result = send(
        room,
        "m.reaction",
        render::reaction(target, key),
        Some(&["reaction", room.room_id().as_str(), target.as_str(), key]),
    )
    .await;
    if let Err(error) = &result
        && error
            .downcast_ref::<matrix_sdk::Error>()
            .and_then(matrix_sdk::Error::client_api_error_kind)
            == Some(&ErrorKind::DuplicateAnnotation)
    {
        return Ok(());
    }
    result.map(|_| ())
}

#[async_trait]
impl FenoChatPlugin for Matrix {
    async fn start_listener(&self, emitter: ChatInboundEmitter) -> Result<()> {
        let matrix = self.clone();
        tokio::spawn(async move {
            let run = async {
                // Share bootstrap with tools that arrive before the listener starts.
                let mut backoff = Duration::from_secs(1);
                let token = loop {
                    match matrix.bootstrap().await {
                        Ok(token) => break token.to_owned(),
                        Err(_) => {
                            tracing::warn!(?backoff, "initial Matrix sync failed; retrying");
                            tokio::time::sleep(backoff).await;
                            backoff = (backoff * 2).min(Duration::from_secs(60));
                        }
                    }
                };
                inbound::listen(&matrix.client, &matrix.own_user, token, &emitter).await
            };
            tokio::select! {
                _ = emitter.closed() => {}
                result = run => {
                    if result.is_err() {
                        tracing::warn!("Matrix notification transport closed");
                    }
                }
            }
        });
        Ok(())
    }

    async fn upsert_status(&self, req: UpsertStatusArgs) -> Result<UpsertStatusResult> {
        let thread = req.thread_id.as_deref().map(event_id).transpose()?;
        let status = req.status_msg_id.as_deref().map(event_id).transpose()?;
        let room = self.room(&req.channel_id).await?;
        let content = render::status(&req);
        let status = if let Some(status) = status {
            // Sending an edit must never change the durable identifiers returned to fenod.
            send(
                &room,
                "m.room.message",
                render::replacement(content, &status),
                None,
            )
            .await?;
            status
        } else {
            let content = render::in_thread(content, thread.as_deref());
            send(
                &room,
                "m.room.message",
                content,
                Some(&["status", &req.channel_id, &req.run_id]),
            )
            .await?
        };
        if req.show_cancel_button {
            react(&room, &status, render::CANCEL).await?;
        }
        Ok(UpsertStatusResult {
            thread_id: thread.unwrap_or_else(|| status.clone()).to_string(),
            status_msg_id: status.to_string(),
        })
    }

    async fn prompt_approval(&self, req: PromptApprovalArgs) -> Result<MessageIdResult> {
        let thread = req.thread_id.as_deref().map(event_id).transpose()?;
        let room = self.room(&req.channel_id).await?;
        let content = render::in_thread(render::approval(&req), thread.as_deref());
        let message_id = send(
            &room,
            "m.room.message",
            content,
            Some(&["approval", &req.channel_id, &req.approval_id]),
        )
        .await?;
        react(&room, &message_id, render::APPROVE).await?;
        react(&room, &message_id, render::DENY).await?;
        Ok(MessageIdResult::new(message_id.to_string()))
    }

    async fn finish_run(&self, req: FinishRunArgs) -> Result<MessageIdResult> {
        let thread = req.thread_id.as_deref().map(event_id).transpose()?;
        let status = req.status_msg_id.as_deref().map(event_id).transpose()?;
        let room = self.room(&req.channel_id).await?;
        let content = render::finish(&req);
        let thread = thread.as_deref().or(status.as_deref());
        if let Some(status) = &status {
            send(
                &room,
                "m.room.message",
                render::replacement(content.clone(), status),
                Some(&["finish-edit", &req.channel_id, &req.run_id, status.as_str()]),
            )
            .await?;
        }
        let message_id = send(
            &room,
            "m.room.message",
            render::in_thread(content, thread),
            Some(&["finish", &req.channel_id, &req.run_id]),
        )
        .await?;
        Ok(MessageIdResult::new(message_id.to_string()))
    }

    async fn ack_input(&self, req: AckInputArgs) -> Result<AckResult> {
        let key = match req.reaction.as_str() {
            "eyes" => "👀",
            "white_check_mark" => "✅",
            "no_entry" => "⛔",
            _ => return Err(anyhow!("unsupported acknowledgement reaction")),
        };
        let target = event_id(&req.message_id)?;
        react(&self.room(&req.channel_id).await?, &target, key).await?;
        Ok(AckResult::default())
    }
}

#[cfg(feature = "e2ee")]
mod crypto {
    use std::{
        fs::{DirBuilder, File, OpenOptions},
        os::unix::fs::DirBuilderExt,
        path::{Path, PathBuf},
    };

    use anyhow::{Context, Result, anyhow};
    use matrix_sdk::{config::StoreConfig, cross_process_lock::CrossProcessLockConfig};

    pub(super) fn data_directory() -> Result<PathBuf> {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(|home| PathBuf::from(home).join(".local/share"))
                    .filter(|path| path.is_absolute())
            })
            .map(|data| data.join("feno/plugins/matrix-crypto"))
            .ok_or_else(|| anyhow!("set XDG_DATA_HOME or HOME for the Matrix crypto store"))
    }

    pub(super) async fn store(
        directory: &Path,
        homeserver: &str,
        user_id: &str,
        device_id: &str,
    ) -> Result<(StoreConfig, File)> {
        // Keep only crypto keys on disk; room state and the sync token remain in memory.
        let directory = directory.join(super::stable_id(&[homeserver, user_id, device_id]));
        DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&directory)
            .context("creating Matrix crypto directory")?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(directory.join("device.lock"))
            .context("opening Matrix crypto device lock")?;
        lock.try_lock()
            .context("Matrix device crypto store is already in use")?;
        let passphrase = std::env::var("MATRIX_CRYPTO_PASSPHRASE")
            .ok()
            .filter(|value| !value.is_empty());
        let crypto = matrix_sdk_sqlite::SqliteCryptoStore::open(directory, passphrase.as_deref())
            .await
            .context("opening Matrix crypto store")?;
        Ok((
            StoreConfig::new(CrossProcessLockConfig::SingleProcess).crypto_store(crypto),
            lock,
        ))
    }
}

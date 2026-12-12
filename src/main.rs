use anyhow::Result;

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::args().any(|arg| arg == "--tools-json") {
        println!(
            "{}",
            serde_json::to_string(&feno_plugin_sdk::chat::tools())?
        );
        return Ok(());
    }

    feno_plugin_sdk::init_tracing();
    feno_plugin_sdk::serve_chat(feno_mcp_matrix::Matrix::from_env().await?).await
}

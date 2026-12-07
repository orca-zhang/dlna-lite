use dlna_lite::{Result, config::Config, server};

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let path = args.next().unwrap_or_else(|| "dlna-lite.toml".into());
    if path == "--help" || path == "-h" || args.next().is_some() {
        println!("Usage: dlna-lite [path/to/dlna-lite.toml]");
        return Ok(());
    }
    server::serve(
        Config::load(path)?,
        None,
        vec![Box::new(|change| {
            println!(
                "catalog revision {} ({} media)",
                change.revision, change.media_count
            );
        })],
        shutdown(),
    )
    .await
}

async fn shutdown() {
    #[cfg(windows)]
    if let Ok(mut interrupt) = tokio::signal::windows::ctrl_break() {
        tokio::select! { _ = interrupt.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
        return;
    }
    #[cfg(unix)]
    if let Ok(mut terminate) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! { _ = terminate.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}

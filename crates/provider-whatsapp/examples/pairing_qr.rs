//! T-49 Step 0 spike: build whatsapp-rust on Windows and reach the pairing
//! QR without scanning. Prints the QR payload, then exits. Not a `_smoke`
//! example: it needs the network, so the gate must not run it.

use std::time::Duration;

use whatsapp_rust::prelude::*;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join("chatmux-wa-spike");
    std::fs::create_dir_all(&dir)?;
    let db_path = dir.join("whatsapp.db");
    let db_url = db_path.to_string_lossy().into_owned();
    let store = SqliteStore::open(&db_url).await?;

    let (qr_tx, mut qr_rx) = tokio::sync::mpsc::channel(1);
    let bot = Bot::builder()
        .with_backend(store)
        .on_qr_code(move |code, _timeout| {
            let qr_tx = qr_tx.clone();
            async move {
                let _ = qr_tx.send(code).await;
            }
        })
        .build()
        .await?;

    let run = tokio::spawn(bot.run());
    let qr = tokio::time::timeout(Duration::from_secs(120), qr_rx.recv()).await?;
    let print_raw = std::env::args().any(|arg| arg == "--raw" || arg == "--print-qr");
    match qr {
        Some(code) => {
            println!("QR OK ({} bytes payload)", code.len());
            if print_raw {
                println!("{code}");
            } else {
                println!(
                    "{}",
                    provider_sidecar::logs::redact_log_line(&format!("qr payload {code}"))
                );
            }
        }
        None => println!("QR MISSING (channel closed before first code)"),
    }
    run.abort();
    Ok(())
}
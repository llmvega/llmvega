//! Enough of an SMTP server to receive what the gateway sends, kept for `GET /_mock/mail`.

use std::sync::Arc;

use axum::{Json, extract::State};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::MockState;

/// One message as it arrived.
#[derive(Debug, Clone)]
pub struct Mail {
    pub to: Vec<String>,
    pub subject: String,
    /// The message's text, headers and quoted-printable soft breaks taken out.
    pub body: String,
}

fn parsed(to: Vec<String>, raw: &str) -> Mail {
    let (headers, body) = raw.split_once("\n\n").unwrap_or((raw, ""));
    let subject = headers.lines().find_map(|l| l.strip_prefix("Subject: ")).unwrap_or_default().to_string();
    let body = body.replace("=\n", "").replace("=3D", "=");
    Mail { to, subject, body }
}

/// Takes mail on `listener` until the process ends.
pub async fn serve_smtp(listener: tokio::net::TcpListener, state: Arc<MockState>) {
    loop {
        let Ok((socket, _)) = listener.accept().await else { continue };
        let state = state.clone();
        tokio::spawn(async move {
            let (read, mut write) = socket.into_split();
            let mut lines = BufReader::new(read).lines();
            if write.write_all(b"220 mock ESMTP\r\n").await.is_err() {
                return;
            }
            let mut in_data = false;
            let mut message = String::new();
            let mut to = Vec::new();
            while let Ok(Some(line)) = lines.next_line().await {
                if in_data {
                    if line == "." {
                        in_data = false;
                        let mail = parsed(std::mem::take(&mut to), &std::mem::take(&mut message));
                        state.mail.lock().unwrap().push(mail);
                        let _ = write.write_all(b"250 ok\r\n").await;
                    } else {
                        message.push_str(line.strip_prefix('.').unwrap_or(&line));
                        message.push('\n');
                    }
                    continue;
                }
                let upper = line.to_uppercase();
                let reply: &[u8] = if upper.starts_with("DATA") {
                    in_data = true;
                    b"354 go ahead\r\n"
                } else if upper.starts_with("QUIT") {
                    let _ = write.write_all(b"221 bye\r\n").await;
                    break;
                } else if let Some(rest) = upper.strip_prefix("RCPT TO:") {
                    let start = line.len() - rest.len();
                    to.push(line[start..].trim().trim_matches(['<', '>']).to_string());
                    b"250 ok\r\n"
                } else if upper.starts_with("EHLO") {
                    b"250-mock\r\n250 8BITMIME\r\n"
                } else {
                    b"250 ok\r\n"
                };
                if write.write_all(reply).await.is_err() {
                    break;
                }
            }
        });
    }
}

pub(crate) async fn list(State(state): State<Arc<MockState>>) -> Json<Value> {
    let mail: Vec<Value> =
        state.mail.lock().unwrap().iter().map(|m| json!({"to": m.to, "subject": m.subject, "body": m.body})).collect();
    Json(Value::Array(mail))
}

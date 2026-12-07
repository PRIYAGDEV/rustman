//! WebSocket connections.
//!
//! One task per connection owns the split sink/stream pair: outgoing text comes
//! in on a channel, incoming frames go out as [`WsEvent`]s. Ping frames are
//! answered transparently and pongs are swallowed.

use std::collections::VecDeque;
use std::sync::mpsc::Sender;

use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};
use tokio_tungstenite::tungstenite::Message;

/// How many log lines a connection keeps.
pub const MAX_LOG_LINES: usize = 5_000;

/// One line of the live message log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogLine {
    pub text: String,
    pub outgoing: bool,
}

/// Appends a line, dropping the oldest once the log is full.
pub fn push_log(log: &mut VecDeque<LogLine>, line: LogLine) {
    log.push_back(line);
    while log.len() > MAX_LOG_LINES {
        log.pop_front();
    }
}

/// Connection state shown by the status dot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WsStatus {
    #[default]
    Disconnected,
    Connecting,
    Connected,
}

/// What the connection task reports back to the UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WsEvent {
    Connected,
    Message { text: String, outgoing: bool },
    Closed(String),
    Error(String),
}

/// Commands the UI sends into the connection task.
#[derive(Debug)]
pub enum WsCommand {
    Text(String),
    Close,
}

/// Rejects anything that is not a websocket URL.
pub fn validate_url(url: &str) -> Result<String, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("set a ws:// or wss:// URL first".to_string());
    }

    let lower = trimmed.to_ascii_lowercase();
    if !(lower.starts_with("ws://") || lower.starts_with("wss://")) {
        return Err("the WebSocket URL must start with ws:// or wss://".to_string());
    }

    Ok(trimmed.to_string())
}

/// Opens the connection on `handle`, returning the command sender.
pub fn connect(
    handle: &tokio::runtime::Handle,
    url: String,
    events: Sender<WsEvent>,
) -> Result<UnboundedSender<WsCommand>, String> {
    let url = validate_url(&url)?;
    let (command_tx, mut command_rx) = unbounded_channel::<WsCommand>();

    handle.spawn(async move {
        let stream = match tokio_tungstenite::connect_async(&url).await {
            Ok((stream, _response)) => stream,
            Err(err) => {
                let _ = events.send(WsEvent::Error(describe(&err)));
                return;
            }
        };

        if events.send(WsEvent::Connected).is_err() {
            return;
        }

        let (mut sink, mut reader) = stream.split();

        loop {
            tokio::select! {
                incoming = reader.next() => {
                    match incoming {
                        Some(Ok(Message::Text(text))) => {
                            if events
                                .send(WsEvent::Message { text, outgoing: false })
                                .is_err()
                            {
                                break;
                            }
                        }
                        Some(Ok(Message::Binary(bytes))) => {
                            let text = format!("<{} bytes of binary data>", bytes.len());
                            if events
                                .send(WsEvent::Message { text, outgoing: false })
                                .is_err()
                            {
                                break;
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            if sink.send(Message::Pong(payload)).await.is_err() {
                                let _ = events.send(WsEvent::Closed("pong failed".to_string()));
                                break;
                            }
                        }
                        // Pongs are handled transparently.
                        Some(Ok(Message::Pong(_))) => {}
                        Some(Ok(Message::Close(frame))) => {
                            let reason = frame
                                .map(|frame| frame.reason.to_string())
                                .unwrap_or_default();
                            let _ = events.send(WsEvent::Closed(reason));
                            break;
                        }
                        Some(Ok(Message::Frame(_))) => {}
                        Some(Err(err)) => {
                            let _ = events.send(WsEvent::Error(describe(&err)));
                            break;
                        }
                        None => {
                            let _ = events.send(WsEvent::Closed(String::new()));
                            break;
                        }
                    }
                }
                command = command_rx.recv() => {
                    match command {
                        Some(WsCommand::Text(text)) => {
                            if sink.send(Message::Text(text)).await.is_err() {
                                let _ = events.send(WsEvent::Error("send failed".to_string()));
                                break;
                            }
                        }
                        Some(WsCommand::Close) | None => {
                            let _ = sink.send(Message::Close(None)).await;
                            let _ = events.send(WsEvent::Closed("client closed".to_string()));
                            break;
                        }
                    }
                }
            }
        }
    });

    Ok(command_tx)
}

fn describe(err: &(dyn std::error::Error + 'static)) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(inner) = source {
        text.push_str(": ");
        text.push_str(&inner.to_string());
        source = inner.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_ws_urls_are_accepted() {
        assert_eq!(
            validate_url(" ws://localhost:8080/x ").unwrap(),
            "ws://localhost:8080/x"
        );
        assert!(validate_url("wss://echo.test/socket").is_ok());
        assert!(validate_url("https://echo.test").is_err());
        assert!(validate_url("").is_err());
    }

    #[test]
    fn log_keeps_the_newest_lines() {
        let mut log = VecDeque::new();
        for index in 0..(MAX_LOG_LINES + 5) {
            push_log(
                &mut log,
                LogLine {
                    text: index.to_string(),
                    outgoing: false,
                },
            );
        }

        assert_eq!(log.len(), MAX_LOG_LINES);
        assert_eq!(log.front().map(|line| line.text.as_str()), Some("5"));
        let newest = (MAX_LOG_LINES + 4).to_string();
        assert_eq!(log.back().map(|line| line.text.as_str()), Some(newest.as_str()));
    }
}

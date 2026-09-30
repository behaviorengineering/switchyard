// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Lists the models an LLM client offers, from its `GET /models` endpoint.
//!
//! The request goes through the system `curl`, the same way the menu runs
//! `launchctl`, so the app needs no HTTP or TLS stack of its own. The key is
//! written to curl's stdin, never to its command line, where other processes
//! could read it.

use std::io::Write;
use std::process::{Command, Stdio};

use serde::Deserialize;

use crate::server_config::Client;

/// The Keychain service that holds keys saved from the route picker. Each
/// item's account is the client's `base_url`, so clients that share a
/// gateway share its key.
#[cfg(target_os = "macos")]
const KEYCHAIN_SERVICE: &str = "Switchyard model list";

/// How long one listing may take before curl gives up.
const TIMEOUT_SECONDS: &str = "20";

/// Why a client's models could not be listed.
#[derive(Clone, Debug, PartialEq)]
pub enum ListError {
    /// The client needs a key and none is set or saved.
    NoKey,
    /// The server answered 401 or 403.
    Rejected(u16),
    Failed(String),
}

impl ListError {
    /// Returns the note the picker shows for this error. The picker always
    /// accepts a typed model ID, so every note offers that.
    pub fn message(&self) -> String {
        match self {
            Self::NoKey => {
                "No key to list this client's models. Save one below, or type a model ID."
                    .to_string()
            }
            Self::Rejected(status) => format!(
                "The server rejected the key (HTTP {status}). Save another below, or type a \
                 model ID."
            ),
            Self::Failed(error) => format!("Could not list models: {error}. Type a model ID."),
        }
    }
}

/// Lists the client's model IDs, sorted. When the client needs a key and
/// `key` is `None`, returns [`ListError::NoKey`] without sending a request.
pub fn list(client: &Client, key: Option<&str>) -> Result<Vec<String>, ListError> {
    if sends_key(client) && key.is_none() {
        return Err(ListError::NoKey);
    }
    fetch(
        &models_url(&client.format, &client.base_url),
        &client.format,
        key,
    )
}

/// Returns the models that contain every word of `query`, ignoring case.
pub fn matching<'a>(models: &'a [String], query: &str) -> Vec<&'a str> {
    let query = query.to_lowercase();
    let words: Vec<&str> = query.split_whitespace().collect();
    models
        .iter()
        .map(String::as_str)
        .filter(|model| {
            let model = model.to_lowercase();
            words.iter().all(|word| model.contains(word))
        })
        .collect()
}

/// Returns the models endpoint for a client. It builds the URL the way the
/// server builds its request URLs: OpenAI clients drop a trailing
/// `/chat/completions` or `/responses`, and Anthropic clients use
/// `/v1/models`.
pub fn models_url(format: &str, base_url: &str) -> String {
    let (base, query) = match base_url.split_once('?') {
        Some((base, query)) => (base, format!("?{query}")),
        None => (base_url, String::new()),
    };
    let base = base.trim_end_matches('/');
    let path = if format == "anthropic_messages" {
        let root = base.strip_suffix("/messages").unwrap_or(base);
        if root.ends_with("/v1") {
            format!("{root}/models")
        } else {
            format!("{root}/v1/models")
        }
    } else {
        let root = base
            .strip_suffix("/chat/completions")
            .or_else(|| base.strip_suffix("/responses"))
            .unwrap_or(base);
        format!("{root}/models")
    };
    format!("{path}{query}")
}

/// Lists the models of clients that share one `base_url`, in order.
///
/// A client with `api_key_env` uses that variable when this process has it.
/// Otherwise a client that sends a key uses the key saved in the Keychain for
/// its `base_url`. This function reads the Keychain at most once, so macOS
/// asks at most once when it needs the user's permission to hand over the key.
pub fn list_all(clients: &[Client]) -> Vec<Result<Vec<String>, ListError>> {
    let mut saved: Option<Option<String>> = None;
    clients
        .iter()
        .map(|client| {
            let key = if sends_key(client) {
                env_key(client).or_else(|| {
                    saved
                        .get_or_insert_with(|| saved_key(&client.base_url))
                        .clone()
                })
            } else {
                None
            };
            list(client, key.as_deref())
        })
        .collect()
}

/// Returns whether the server sends this client a key. If it does, listing
/// the client's models needs a key too.
fn sends_key(client: &Client) -> bool {
    client.forward_auth || client.api_key_env.is_some()
}

fn env_key(client: &Client) -> Option<String> {
    client
        .api_key_env
        .as_deref()
        .and_then(|variable| std::env::var(variable).ok())
        .filter(|key| !key.trim().is_empty())
}

#[cfg(target_os = "macos")]
fn saved_key(base_url: &str) -> Option<String> {
    let bytes =
        security_framework::passwords::get_generic_password(KEYCHAIN_SERVICE, base_url).ok()?;
    String::from_utf8(bytes)
        .ok()
        .filter(|key| !key.trim().is_empty())
}

#[cfg(not(target_os = "macos"))]
fn saved_key(_base_url: &str) -> Option<String> {
    None
}

/// Saves a key in the login Keychain for every client with this `base_url`.
#[cfg(target_os = "macos")]
pub fn save_key(base_url: &str, key: &str) -> Result<(), String> {
    security_framework::passwords::set_generic_password(
        KEYCHAIN_SERVICE,
        base_url,
        key.trim().as_bytes(),
    )
    .map_err(|error| format!("save the key in the Keychain: {error}"))
}

fn fetch(url: &str, format: &str, key: Option<&str>) -> Result<Vec<String>, ListError> {
    let failed = |error: String| ListError::Failed(error);
    let mut child = Command::new("curl")
        // curl honors `-q` only as its first argument. `-q` makes curl ignore
        // ~/.curlrc, where a `verbose` line would print the key into the
        // error text that the window shows.
        .args([
            "-q",
            "--silent",
            "--show-error",
            "--max-time",
            TIMEOUT_SECONDS,
        ])
        // Read request headers from stdin, one per line.
        .args(["--header", "@-"])
        .args(["--write-out", "\n%{http_code}", url])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| failed(format!("run curl: {error}")))?;
    if let Some(mut stdin) = child.stdin.take() {
        let headers = match (key, format) {
            (Some(key), "anthropic_messages") => {
                format!("x-api-key: {key}\nanthropic-version: 2023-06-01\n")
            }
            (Some(key), _) => format!("Authorization: Bearer {key}\n"),
            (None, _) => String::new(),
        };
        stdin
            .write_all(headers.as_bytes())
            .map_err(|error| failed(format!("send headers to curl: {error}")))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|error| failed(format!("run curl: {error}")))?;
    if !output.status.success() {
        return Err(failed(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let (body, status) = stdout.rsplit_once('\n').unwrap_or(("", &stdout));
    match status.trim().parse::<u16>() {
        Ok(200) => parse_ids(body).map_err(failed),
        Ok(status @ (401 | 403)) => Err(ListError::Rejected(status)),
        Ok(status) => Err(failed(format!("{url} answered HTTP {status}"))),
        Err(_) => Err(failed(format!("{url} sent no HTTP status"))),
    }
}

/// Parses the model IDs. OpenAI and Anthropic both answer with
/// `{"data": [{"id": ...}, ...]}`.
fn parse_ids(body: &str) -> Result<Vec<String>, String> {
    #[derive(Deserialize)]
    struct Listing {
        data: Vec<Entry>,
    }
    #[derive(Deserialize)]
    struct Entry {
        id: String,
    }

    let listing: Listing = serde_json::from_str(body)
        .map_err(|error| format!("the model list is not the expected JSON: {error}"))?;
    let mut ids: Vec<String> = listing.data.into_iter().map(|entry| entry.id).collect();
    ids.sort();
    ids.dedup();
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::mpsc;

    /// Serves one response and reports the request headers it received.
    fn serve(response: &'static str) -> (String, mpsc::Receiver<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/v1", listener.local_addr().expect("addr"));
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut lines = Vec::new();
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|read| read > 0) && line != "\r\n" {
                lines.push(line.trim_end().to_string());
                line.clear();
            }
            let _ = stream.write_all(response.as_bytes());
            let _ = sender.send(lines);
        });
        (url, receiver)
    }

    fn forwarding_client(base_url: &str) -> Client {
        Client {
            name: "gateway".to_string(),
            format: "openai_chat".to_string(),
            base_url: base_url.to_string(),
            api_key_env: None,
            forward_auth: true,
        }
    }

    #[test]
    fn lists_models_with_the_key_as_a_bearer_token() {
        let (url, requests) = serve(
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n\
             {\"data\":[{\"id\":\"model-b\"},{\"id\":\"model-a\"}]}",
        );

        let models = list(&forwarding_client(&url), Some("test-key"));

        assert_eq!(
            models,
            Ok(vec!["model-a".to_string(), "model-b".to_string()])
        );
        let request = requests.recv().expect("request");
        assert_eq!(request[0], "GET /v1/models HTTP/1.1");
        assert!(
            request.contains(&"Authorization: Bearer test-key".to_string()),
            "{request:?}"
        );
    }

    #[test]
    fn reports_a_rejected_key_and_a_missing_key() {
        let (url, _requests) = serve("HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\r\n{}");
        let client = forwarding_client(&url);

        assert_eq!(list(&client, Some("wrong")), Err(ListError::Rejected(401)));
        assert_eq!(list(&client, None), Err(ListError::NoKey));
    }

    #[test]
    fn builds_the_models_url_like_the_server_builds_request_urls() {
        for (format, base_url, expected) in [
            (
                "openai_chat",
                "https://api.example/v1/",
                "https://api.example/v1/models",
            ),
            (
                "openai_responses",
                "https://api.example/v1/responses",
                "https://api.example/v1/models",
            ),
            (
                "anthropic_messages",
                "https://api.example",
                "https://api.example/v1/models",
            ),
            (
                "anthropic_messages",
                "https://api.example/v1/messages",
                "https://api.example/v1/models",
            ),
            (
                "openai_chat",
                "https://api.example/v1?api-version=1",
                "https://api.example/v1/models?api-version=1",
            ),
        ] {
            assert_eq!(
                models_url(format, base_url),
                expected,
                "{format} {base_url}"
            );
        }
    }

    #[test]
    fn matches_every_word_ignoring_case() {
        let models = [
            "azure/anthropic/claude-opus-5-5".to_string(),
            "aws/anthropic/bedrock-claude-opus-5-5".to_string(),
            "openai/openai/gpt-5.6-sol".to_string(),
        ];

        assert_eq!(
            matching(&models, "Azure OPUS"),
            ["azure/anthropic/claude-opus-5-5"]
        );
        assert_eq!(matching(&models, "").len(), 3);
    }
}

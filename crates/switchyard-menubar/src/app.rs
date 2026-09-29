// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Menu state: reads the log, probes the server, and runs menu actions.

use std::process::Command;

use chrono::Local;

use crate::config::Config;
use crate::health::probe;
use crate::rollup;
use crate::summary::{Row, build};

/// Reads the settings once and answers with fresh menu rows on demand.
pub struct App {
    pub config: Config,
}

impl App {
    pub fn new(config: Config) -> Self {
        Self { config }
    }

    /// Rereads the log, probes the server, and rebuilds the menu body.
    pub fn refresh(&self) -> Vec<Row> {
        let usage = rollup::read(&self.config.routing_log, Local::now().date_naive())
            .unwrap_or_else(|error| {
                eprintln!(
                    "switchyard-menubar: read {}: {error}",
                    self.config.routing_log.display()
                );
                rollup::Usage::default()
            });
        build(probe(&self.config.server_url), &usage, &self.config)
    }

    /// Restarts the server's LaunchAgent.
    pub fn restart_server(&self) -> Result<(), String> {
        let uid = run("id", &["-u"])?;
        let target = format!("gui/{}/{}", uid.trim(), self.config.launchd_label);
        run("launchctl", &["kickstart", "-k", &target]).map(|_| ())
    }

    /// Opens a config file in the user's editor.
    pub fn open(&self, path: &std::path::Path) -> Result<(), String> {
        run("open", &["-t", &path.display().to_string()]).map(|_| ())
    }
}

/// Runs a command, returning its stdout or a message naming what failed.
fn run(program: &str, args: &[&str]) -> Result<String, String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|error| format!("run {program}: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "{program} {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_reads_the_configured_log() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("routing.jsonl");
        let ts = Local::now().to_rfc3339();
        std::fs::write(
            &path,
            format!(
                r#"{{"ts":"{ts}","model":"luna","tier":"","prompt_tokens":1000,"cached_tokens":0,"completion_tokens":100,"reasoning_tokens":0}}"#
            ) + "\n",
        )
        .expect("write log");

        let app = App::new(Config {
            routing_log: path,
            ..Config::default()
        });
        let rows = app.refresh();

        assert!(
            rows.contains(&Row::Label("Today — 1 request · 1100 tokens".to_string())),
            "unexpected rows: {rows:?}"
        );
    }

    #[test]
    fn reports_which_command_failed() {
        let error = run("switchyard-does-not-exist", &[]).expect_err("missing program");

        assert!(error.contains("switchyard-does-not-exist"));
    }
}

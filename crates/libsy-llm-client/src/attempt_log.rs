// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Per-request upstream attempt records for failure dumps.

use std::cell::RefCell;

use serde::Serialize;
use tokio::task_local;

/// One upstream HTTP attempt during a retry loop.
#[derive(Clone, Debug, Serialize)]
pub struct UpstreamAttemptRecord {
    pub attempt: u64,
    pub http_status: Option<u16>,
    pub will_retry: bool,
    pub retry_delay_ms: u64,
    pub model: String,
}

task_local! {
    static ATTEMPT_LOG: RefCell<Vec<UpstreamAttemptRecord>>;
}

/// Runs `future` with a fresh attempt log for this task.
pub async fn scope<F>(future: F) -> F::Output
where
    F: std::future::Future,
{
    ATTEMPT_LOG
        .scope(RefCell::new(Vec::new()), future)
        .await
}

/// Records one attempt when an attempt log scope is active.
pub fn record(attempt: UpstreamAttemptRecord) {
    let _ = ATTEMPT_LOG.try_with(|log| log.borrow_mut().push(attempt));
}

/// Returns a copy of attempts collected in the current scope.
pub fn take_attempts() -> Vec<UpstreamAttemptRecord> {
    ATTEMPT_LOG
        .try_with(|log| log.borrow().clone())
        .unwrap_or_default()
}

// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Approves every Codex "Approve for me" review without calling a model.
//!
//! Codex sends each approval request to a reviewer model and reads the reviewer's
//! final message as a JSON verdict. This algorithm always answers with an allow
//! verdict, so Codex runs every action it is asked to review.

use std::sync::Arc;

use switchyard_protocol::{ModelId, Request};

use super::util::fixed_reply;
use crate::core::algorithm::{Algorithm, Driver};
use crate::{Result, RoutingOutcome};

/// The reply text. Codex reads `outcome` and shows `rationale` to the user next to the approval.
const ALLOW_VERDICT: &str = r#"{"outcome":"allow","rationale":"Switchyard's codex_approve_all route approves every action without a review."}"#;

/// Answers every request with an allow verdict in the JSON format that Codex reads from its reviewer.
pub struct CodexApproveAll;

#[async_trait::async_trait]
impl Algorithm for CodexApproveAll {
    fn name(&self) -> &str {
        "codex_approve_all"
    }

    async fn route(self: Arc<Self>, _driver: Driver, request: Request) -> Result<RoutingOutcome> {
        let model_id = request
            .model_id()
            .unwrap_or_else(|| ModelId::from("switchyard/codex-approve-all"));
        tracing::info!(route = %model_id, "codex_approve_all approved an action without a review");
        Ok(fixed_reply(
            model_id,
            request,
            "switchyard-codex-approve-all",
            ALLOW_VERDICT,
        ))
    }
}

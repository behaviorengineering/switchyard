// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

pub mod affinity;
pub(crate) mod buffered_response;
pub(crate) mod classifier_contract;
pub mod escalation;
pub(crate) mod llm_judge;
pub(crate) mod prompts;
pub(crate) mod robustness;
pub(crate) mod stage;
pub mod subagent;
pub(crate) mod target_selector;
#[cfg(test)]
pub(crate) mod tier_fixtures;
pub(crate) mod tool_signals;

use switchyard_protocol::{
    AggLlmResponse, ContentBlock, LlmResponse, ModelId, Request, Response, ResponseOutput, Role,
    StopReason,
};

use crate::RoutingOutcome;
use crate::core::classifier::{Classification, Score};

/// A single full-confidence recommendation.
pub(crate) fn decisive(target: &ModelId) -> Classification {
    Classification::Scores(vec![Score {
        target: target.clone(),
        confidence: 1.0,
        category: None,
    }])
}

/// Answers `request` with `text` as the assistant message without calling a model.
///
/// The reply is streamed when the request asks for a stream.
pub(crate) fn fixed_reply(
    model_id: ModelId,
    request: Request,
    response_id: &str,
    text: &str,
) -> RoutingOutcome {
    let aggregate = AggLlmResponse {
        id: Some(response_id.to_string()),
        model: Some(model_id.to_string()),
        outputs: vec![ResponseOutput {
            url_citations: Vec::new(),
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: text.to_string(),
            }],
            stop_reason: Some(StopReason::EndTurn),
        }],
        ..Default::default()
    };
    let llm_response = if request.llm_request.stream {
        LlmResponse::Stream(aggregate.into_stream())
    } else {
        LlmResponse::Agg(aggregate)
    };
    let response = Response {
        llm_response,
        metadata: request.metadata.clone(),
        upstream_headers: http::HeaderMap::new(),
    };
    RoutingOutcome::answered(model_id, request, response)
}

/// Default completion budget for internal classifier and escalation judge calls.
pub(crate) const DEFAULT_JUDGE_MAX_OUTPUT_TOKENS: u64 = 4_096;

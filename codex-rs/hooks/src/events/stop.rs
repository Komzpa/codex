use std::path::PathBuf;

use codex_protocol::ThreadId;
use codex_protocol::items::HookPromptFragment;
use codex_protocol::protocol::HookCompletedEvent;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::HookOutputEntry;
use codex_protocol::protocol::HookOutputEntryKind;
use codex_protocol::protocol::HookRunStatus;
use codex_protocol::protocol::HookRunSummary;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde_json::Map;
use serde_json::Value;

use super::common;
use crate::ContextWindowUsage;
use crate::engine::ClaudeHooksEngine;
use crate::engine::ConfiguredHandler;
use crate::engine::HandlerRunResult;
use crate::engine::HandlerSourcePath;
use crate::engine::dispatcher;
use crate::engine::output_parser;
use crate::schema::NullableString;
use crate::schema::StopCommandInput;
use crate::schema::SubagentStopCommandInput;

#[derive(Debug, Clone)]
pub struct StopRequest {
    pub session_id: ThreadId,
    pub turn_id: String,
    pub cwd: AbsolutePathBuf,
    pub transcript_path: Option<PathBuf>,
    pub model: String,
    pub permission_mode: String,
    pub request_metadata: Option<Map<String, Value>>,
    pub stop_hook_active: bool,
    pub last_assistant_message: Option<String>,
    pub context_window: ContextWindowUsage,
    pub goal_context: Option<codex_protocol::goal_execution::GoalExecutionContext>,
    pub target: StopHookTarget,
}

#[derive(Debug, Clone)]
pub enum StopHookTarget {
    Stop,
    /// Internal memory work runs policy and executor hooks, not project completion checks.
    MemoryConsolidation,
    SubagentStop {
        agent_id: String,
        agent_type: String,
        agent_transcript_path: Option<PathBuf>,
    },
}

impl StopHookTarget {
    fn event_name(&self) -> HookEventName {
        match self {
            Self::Stop | Self::MemoryConsolidation => HookEventName::Stop,
            Self::SubagentStop { .. } => HookEventName::SubagentStop,
        }
    }

    fn matcher_input(&self) -> Option<&str> {
        match self {
            Self::Stop | Self::MemoryConsolidation => None,
            Self::SubagentStop { agent_type, .. } => Some(agent_type.as_str()),
        }
    }

    fn select_handlers(&self, handlers: &[ConfiguredHandler]) -> Vec<ConfiguredHandler> {
        dispatcher::select_handlers(handlers, self.event_name(), self.matcher_input())
            .into_iter()
            .filter(|handler| {
                !matches!(self, Self::MemoryConsolidation)
                    || handler.runs_for_memory_consolidation()
            })
            .collect()
    }
}

#[derive(Debug, Default)]
pub struct StopOutcome {
    pub hook_events: Vec<HookCompletedEvent>,
    pub should_stop: bool,
    pub stop_reason: Option<String>,
    pub should_block: bool,
    pub block_reason: Option<String>,
    pub should_compact: bool,
    pub continuation_fragments: Vec<HookPromptFragment>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct StopHandlerData {
    should_stop: bool,
    stop_reason: Option<String>,
    should_block: bool,
    block_reason: Option<String>,
    should_compact: bool,
    continuation_fragments: Vec<HookPromptFragment>,
}

pub(crate) fn preview(
    handlers: &[ConfiguredHandler],
    request: &StopRequest,
) -> Vec<HookRunSummary> {
    request
        .target
        .select_handlers(handlers)
        .into_iter()
        .filter(|handler| {
            !matches!(
                handler.source_path,
                HandlerSourcePath::ExecutorScoped { .. }
            )
        })
        .map(|handler| dispatcher::running_summary(&handler))
        .collect()
}

pub(crate) async fn run(engine: &ClaudeHooksEngine, request: StopRequest) -> StopOutcome {
    let matched = request.target.select_handlers(&engine.handlers);
    if matched.is_empty() {
        return StopOutcome {
            hook_events: Vec::new(),
            should_stop: false,
            stop_reason: None,
            should_block: false,
            block_reason: None,
            should_compact: false,
            continuation_fragments: Vec::new(),
        };
    }

    // Memory workers terminate on managed rejection rather than continuing the turn,
    // so their executor cleanup must also run when a managed hook blocks completion.
    let (executor_cleanup, matched): (Vec<_>, Vec<_>) = matched.into_iter().partition(|handler| {
        matches!(request.target, StopHookTarget::MemoryConsolidation)
            && matches!(
                handler.source_path,
                HandlerSourcePath::ExecutorScoped { .. }
            )
    });
    let input = match request.target {
        StopHookTarget::Stop | StopHookTarget::MemoryConsolidation => {
            match stop_command_input_json(&request) {
                Ok(input) => input,
                Err(error) => {
                    return serialization_failure_outcome(
                        common::serialization_failure_hook_events(
                            matched,
                            Some(request.turn_id),
                            format!("failed to serialize stop hook input: {error}"),
                        ),
                    );
                }
            }
        }
        StopHookTarget::SubagentStop {
            agent_id,
            agent_type,
            agent_transcript_path,
        } => {
            let input = SubagentStopCommandInput {
                session_id: request.session_id.to_string(),
                turn_id: request.turn_id.clone(),
                transcript_path: NullableString::from_path(request.transcript_path.clone()),
                agent_transcript_path: NullableString::from_path(agent_transcript_path),
                workspace_roots: None,
                cwd: request.cwd.display().to_string(),
                hook_event_name: "SubagentStop".to_string(),
                model: request.model.clone(),
                permission_mode: request.permission_mode.clone(),
                stop_hook_active: request.stop_hook_active,
                agent_id,
                agent_type,
                last_assistant_message: NullableString::from_string(
                    request.last_assistant_message.clone(),
                ),
                goal_context: request.goal_context.clone(),
            };
            match serde_json::to_value(input) {
                Ok(input) => input,
                Err(error) => {
                    return serialization_failure_outcome(
                        common::serialization_failure_hook_events(
                            matched,
                            Some(request.turn_id),
                            format!("failed to serialize subagent stop hook input: {error}"),
                        ),
                    );
                }
            }
        }
    };

    let results = dispatcher::execute_handlers_with_metadata(
        engine,
        matched,
        &input,
        request.cwd.as_path(),
        Some(request.turn_id.clone()),
        request.request_metadata.as_ref(),
        parse_completed,
    )
    .await;

    if !executor_cleanup.is_empty() {
        dispatcher::execute_handlers_with_metadata(
            engine,
            executor_cleanup,
            &input,
            request.cwd.as_path(),
            Some(request.turn_id),
            request.request_metadata.as_ref(),
            parse_completed,
        )
        .await;
    }

    let aggregate = aggregate_results(results.iter().map(|result| &result.data));

    StopOutcome {
        hook_events: results.into_iter().map(|result| result.completed).collect(),
        should_stop: aggregate.should_stop,
        stop_reason: aggregate.stop_reason,
        should_block: aggregate.should_block,
        block_reason: aggregate.block_reason,
        should_compact: aggregate.should_compact,
        continuation_fragments: aggregate.continuation_fragments,
    }
}

fn stop_command_input_json(request: &StopRequest) -> Result<Value, serde_json::Error> {
    serde_json::to_value(StopCommandInput {
        session_id: request.session_id.to_string(),
        turn_id: request.turn_id.clone(),
        transcript_path: NullableString::from_path(request.transcript_path.clone()),
        workspace_roots: None,
        cwd: request.cwd.display().to_string(),
        hook_event_name: "Stop".to_string(),
        model: request.model.clone(),
        permission_mode: request.permission_mode.clone(),
        stop_hook_active: request.stop_hook_active,
        last_assistant_message: NullableString::from_string(request.last_assistant_message.clone()),
        context_window: request.context_window.clone(),
        goal_context: request.goal_context.clone(),
    })
}

fn parse_completed(
    handler: &ConfiguredHandler,
    run_result: HandlerRunResult,
    turn_id: Option<String>,
) -> dispatcher::ParsedHandler<StopHandlerData> {
    let mut entries = Vec::new();
    let mut status = HookRunStatus::Completed;
    let mut should_stop = false;
    let mut stop_reason = None;
    let mut should_block = false;
    let mut block_reason = None;
    let mut should_compact = false;
    let mut continuation_prompt = None;
    let hook_event_name = match handler.event_name {
        HookEventName::Stop | HookEventName::SubagentStop => handler.event_name,
        event_name => {
            panic!("expected stop hook event, got {event_name:?}");
        }
    };

    match run_result.error.as_deref() {
        Some(error) => {
            status = HookRunStatus::Failed;
            entries.push(HookOutputEntry {
                kind: HookOutputEntryKind::Error,
                text: error.to_string(),
            });
        }
        None => match run_result.exit_code {
            Some(0) => {
                let trimmed_stdout = run_result.stdout.trim();
                if trimmed_stdout.is_empty() {
                } else if let Some(parsed) = match hook_event_name {
                    HookEventName::Stop => output_parser::parse_stop(&run_result.stdout),
                    HookEventName::SubagentStop => {
                        output_parser::parse_subagent_stop(&run_result.stdout)
                    }
                    _ => unreachable!("validated stop hook event"),
                } {
                    if let Some(system_message) = parsed.universal.system_message {
                        entries.push(HookOutputEntry {
                            kind: HookOutputEntryKind::Warning,
                            text: system_message,
                        });
                    }
                    let _ = parsed.universal.suppress_output;
                    if handler.can_apply_control_effects() {
                        if parsed.should_compact {
                            should_compact = true;
                        }
                        if !parsed.universal.continue_processing {
                            status = HookRunStatus::Stopped;
                            should_stop = true;
                            stop_reason = parsed.universal.stop_reason.clone();
                            if let Some(stop_reason_text) = parsed.universal.stop_reason {
                                entries.push(HookOutputEntry {
                                    kind: HookOutputEntryKind::Stop,
                                    text: stop_reason_text,
                                });
                            }
                        } else if let Some(invalid_block_reason) = parsed.invalid_block_reason {
                            status = HookRunStatus::Failed;
                            entries.push(HookOutputEntry {
                                kind: HookOutputEntryKind::Error,
                                text: invalid_block_reason,
                            });
                        } else if parsed.should_block
                            && let Some(reason) =
                                parsed.reason.as_deref().and_then(common::trimmed_non_empty)
                        {
                            status = HookRunStatus::Blocked;
                            should_block = true;
                            block_reason = Some(reason.clone());
                            continuation_prompt = Some(reason.clone());
                            entries.push(HookOutputEntry {
                                kind: HookOutputEntryKind::Feedback,
                                text: reason,
                            });
                        }
                    }
                } else if handler.can_apply_control_effects()
                    || output_parser::looks_like_json(&run_result.stdout)
                {
                    status = HookRunStatus::Failed;
                    entries.push(HookOutputEntry {
                        kind: HookOutputEntryKind::Error,
                        text: match hook_event_name {
                            HookEventName::Stop => "hook returned invalid stop hook JSON output",
                            HookEventName::SubagentStop => {
                                "hook returned invalid subagent stop hook JSON output"
                            }
                            _ => unreachable!("validated stop hook event"),
                        }
                        .to_string(),
                    });
                }
            }
            Some(2) if handler.can_apply_control_effects() => {
                if let Some(reason) = common::trimmed_non_empty(&run_result.stderr) {
                    status = HookRunStatus::Blocked;
                    should_block = true;
                    block_reason = Some(reason.clone());
                    continuation_prompt = Some(reason.clone());
                    entries.push(HookOutputEntry {
                        kind: HookOutputEntryKind::Feedback,
                        text: reason,
                    });
                } else {
                    status = HookRunStatus::Failed;
                    entries.push(HookOutputEntry {
                        kind: HookOutputEntryKind::Error,
                        text: match hook_event_name {
                            HookEventName::Stop => {
                                "Stop hook exited with code 2 but did not write a continuation prompt to stderr"
                            }
                            HookEventName::SubagentStop => {
                                "SubagentStop hook exited with code 2 but did not write a continuation prompt to stderr"
                            }
                            _ => unreachable!("validated stop hook event"),
                        }
                        .to_string(),
                    });
                }
            }
            Some(exit_code) => {
                status = HookRunStatus::Failed;
                entries.push(HookOutputEntry {
                    kind: HookOutputEntryKind::Error,
                    text: format!("hook exited with code {exit_code}"),
                });
            }
            None => {
                status = HookRunStatus::Failed;
                entries.push(HookOutputEntry {
                    kind: HookOutputEntryKind::Error,
                    text: "hook exited without a status code".to_string(),
                });
            }
        },
    }

    if let Some(reason) = common::apply_failure_policy(handler, &mut status, &mut entries) {
        should_block = true;
        block_reason = Some(reason.clone());
        continuation_prompt = Some(reason);
    }

    let completed = HookCompletedEvent {
        turn_id,
        run: dispatcher::completed_summary(handler, &run_result, status, entries),
    };
    let continuation_fragments = continuation_prompt
        .map(|prompt| {
            vec![HookPromptFragment {
                text: prompt,
                hook_run_id: completed.run.id.clone(),
                metadata: run_result.context_metadata,
            }]
        })
        .unwrap_or_default();

    dispatcher::ParsedHandler {
        completed,
        data: StopHandlerData {
            should_stop,
            stop_reason,
            should_block,
            block_reason,
            should_compact,
            continuation_fragments,
        },
        completion_order: 0,
    }
}

fn aggregate_results<'a>(
    results: impl IntoIterator<Item = &'a StopHandlerData>,
) -> StopHandlerData {
    let results = results.into_iter().collect::<Vec<_>>();
    let should_stop = results.iter().any(|result| result.should_stop);
    let stop_reason = results.iter().find_map(|result| result.stop_reason.clone());
    let should_block = !should_stop && results.iter().any(|result| result.should_block);
    let should_compact = results.iter().any(|result| result.should_compact);
    let block_reason = if should_block {
        common::join_text_chunks(
            results
                .iter()
                .filter_map(|result| result.block_reason.clone())
                .collect(),
        )
    } else {
        None
    };
    let continuation_fragments = if should_block {
        results
            .iter()
            .filter(|result| result.should_block)
            .flat_map(|result| result.continuation_fragments.clone())
            .collect()
    } else {
        Vec::new()
    };

    StopHandlerData {
        should_stop,
        stop_reason,
        should_block,
        block_reason,
        should_compact,
        continuation_fragments,
    }
}

fn serialization_failure_outcome(hook_events: Vec<HookCompletedEvent>) -> StopOutcome {
    let block_reason = common::failure_block_reason(&hook_events);
    let continuation_fragments = hook_events
        .iter()
        .filter(|event| event.run.status == HookRunStatus::Blocked)
        .map(|event| HookPromptFragment {
            text: format!(
                "{:?} hook failed. This hook is configured to block continuation on failure.",
                event.run.event_name
            ),
            hook_run_id: event.run.id.clone(),
            metadata: codex_protocol::models::ContentItemMetadata::harness(),
        })
        .collect();
    StopOutcome {
        hook_events,
        should_stop: false,
        stop_reason: None,
        should_block: block_reason.is_some(),
        block_reason,
        should_compact: false,
        continuation_fragments,
    }
}

#[cfg(test)]
mod tests {
    use codex_protocol::ThreadId;
    use codex_protocol::protocol::HookEventName;
    use codex_protocol::protocol::HookOutputEntry;
    use codex_protocol::protocol::HookOutputEntryKind;
    use codex_protocol::protocol::HookRunStatus;
    use codex_utils_absolute_path::test_support::PathBufExt;
    use codex_utils_absolute_path::test_support::test_path_buf;
    use pretty_assertions::assert_eq;

    use codex_protocol::items::HookPromptFragment;

    use super::StopHandlerData;
    use super::aggregate_results;
    use super::parse_completed;
    use super::stop_command_input_json;
    use crate::ContextWindowUsage;
    use crate::engine::ConfiguredHandler;
    use crate::engine::HandlerRunResult;

    #[test]
    fn stop_input_includes_engine_context_usage() {
        let request = super::StopRequest {
            session_id: ThreadId::new(),
            turn_id: "turn-1".to_string(),
            cwd: test_path_buf("/tmp").abs(),
            transcript_path: None,
            model: "gpt-test".to_string(),
            permission_mode: "default".to_string(),
            request_metadata: None,
            stop_hook_active: false,
            last_assistant_message: None,
            goal_context: None,
            context_window: ContextWindowUsage {
                active_context_tokens: Some(123),
                auto_compact_scope_tokens: Some(100),
                auto_compact_scope_limit: Some(900),
                buffered_auto_compact_limit: Some(1000),
                full_context_window_limit: Some(1200),
                base_window_tokens_remaining: Some(800),
                auto_compact_window_prefill_tokens: Some(23),
                full_context_window_limit_reached: Some(false),
                token_limit_reached: Some(false),
            },
            target: super::StopHookTarget::Stop,
        };
        let input: serde_json::Value =
            stop_command_input_json(&request).expect("serialize stop input");
        assert_eq!(input["active_context_tokens"], 123);
        assert_eq!(input["buffered_auto_compact_limit"], 1000);
        assert_eq!(input["token_limit_reached"], false);
    }

    #[test]
    fn empty_stop_hook_output_changes_nothing() {
        let parsed = parse_completed(
            &handler(),
            run_result(Some(0), "{}", ""),
            Some("turn-1".to_string()),
        );
        assert!(!parsed.data.should_stop);
        assert!(!parsed.data.should_block);
        assert_eq!(parsed.data.stop_reason, None);
    }

    #[test]
    fn stop_hook_request_compaction_sets_control_effect() {
        let parsed = parse_completed(
            &handler(),
            run_result(
                Some(0),
                r#"{"hookSpecificOutput":{"hookEventName":"Stop","requestCompaction":true}}"#,
                "",
            ),
            Some("turn-1".to_string()),
        );

        assert!(parsed.data.should_compact);
    }

    #[test]
    fn stop_hook_request_compaction_false_does_not_set_control_effect() {
        let parsed = parse_completed(
            &handler(),
            run_result(
                Some(0),
                r#"{"hookSpecificOutput":{"hookEventName":"Stop","requestCompaction":false}}"#,
                "",
            ),
            Some("turn-1".to_string()),
        );

        assert!(!parsed.data.should_compact);
    }

    #[test]
    fn async_stop_hook_request_compaction_does_not_set_control_effect() {
        let parsed = parse_completed(
            &handler_with_async(/*async*/ true),
            run_result(
                Some(0),
                r#"{"hookSpecificOutput":{"hookEventName":"Stop","requestCompaction":true}}"#,
                "",
            ),
            Some("turn-1".to_string()),
        );

        assert!(!parsed.data.should_compact);
    }

    #[test]
    fn block_decision_with_reason_sets_continuation_prompt() {
        let parsed = parse_completed(
            &handler(),
            run_result(
                Some(0),
                r#"{"decision":"block","reason":"retry with tests"}"#,
                "",
            ),
            Some("turn-1".to_string()),
        );

        assert_eq!(
            parsed.data,
            StopHandlerData {
                should_stop: false,
                stop_reason: None,
                should_block: true,
                block_reason: Some("retry with tests".to_string()),
                should_compact: false,
                continuation_fragments: vec![HookPromptFragment {
                    text: "retry with tests".to_string(),
                    hook_run_id: parsed.completed.run.id.clone(),
                    metadata: codex_protocol::models::ContentItemMetadata::harness(),
                }],
            }
        );
        assert_eq!(parsed.completed.run.status, HookRunStatus::Blocked);
    }

    #[test]
    fn block_decision_without_reason_is_invalid() {
        let parsed = parse_completed(
            &handler(),
            run_result(Some(0), r#"{"decision":"block"}"#, ""),
            Some("turn-1".to_string()),
        );

        assert_eq!(parsed.data, StopHandlerData::default());
        assert_eq!(parsed.completed.run.status, HookRunStatus::Failed);
        assert_eq!(
            parsed.completed.run.entries,
            vec![HookOutputEntry {
                kind: HookOutputEntryKind::Error,
                text: "Stop hook returned decision:block without a non-empty reason".to_string(),
            }]
        );

        let async_handler = handler_with_async(/*async*/ true);
        let parsed = parse_completed(
            &async_handler,
            run_result(Some(0), r#"{"decision":"block"}"#, ""),
            Some("turn-1".to_string()),
        );
        assert_eq!(parsed.completed.run.status, HookRunStatus::Completed);
        assert_eq!(parsed.completed.run.entries, Vec::new());
    }

    #[test]
    fn continue_false_overrides_block_decision() {
        let parsed = parse_completed(
            &handler(),
            run_result(
                Some(0),
                r#"{"continue":false,"stopReason":"done","decision":"block","reason":"keep going"}"#,
                "",
            ),
            Some("turn-1".to_string()),
        );

        assert_eq!(
            parsed.data,
            StopHandlerData {
                should_stop: true,
                stop_reason: Some("done".to_string()),
                should_block: false,
                block_reason: None,
                should_compact: false,
                continuation_fragments: Vec::new(),
            }
        );
        assert_eq!(parsed.completed.run.status, HookRunStatus::Stopped);
    }

    #[test]
    fn exit_code_two_uses_stderr_feedback_only() {
        let parsed = parse_completed(
            &handler(),
            run_result(Some(2), "ignored stdout", "retry with tests"),
            Some("turn-1".to_string()),
        );

        assert_eq!(
            parsed.data,
            StopHandlerData {
                should_stop: false,
                stop_reason: None,
                should_block: true,
                block_reason: Some("retry with tests".to_string()),
                should_compact: false,
                continuation_fragments: vec![HookPromptFragment {
                    text: "retry with tests".to_string(),
                    hook_run_id: parsed.completed.run.id.clone(),
                    metadata: codex_protocol::models::ContentItemMetadata::harness(),
                }],
            }
        );
        assert_eq!(parsed.completed.run.status, HookRunStatus::Blocked);
    }

    #[test]
    fn exit_code_two_without_stderr_does_not_block() {
        let parsed = parse_completed(
            &handler(),
            run_result(Some(2), "", "   "),
            /*turn_id*/ None,
        );

        assert_eq!(parsed.data, StopHandlerData::default());
        assert_eq!(parsed.completed.run.status, HookRunStatus::Failed);
        assert_eq!(
            parsed.completed.run.entries,
            vec![HookOutputEntry {
                kind: HookOutputEntryKind::Error,
                text:
                    "Stop hook exited with code 2 but did not write a continuation prompt to stderr"
                        .to_string(),
            }]
        );
    }

    #[test]
    fn block_decision_with_blank_reason_fails_instead_of_blocking() {
        let parsed = parse_completed(
            &handler(),
            run_result(Some(0), "{\"decision\":\"block\",\"reason\":\"   \"}", ""),
            Some("turn-1".to_string()),
        );

        assert_eq!(parsed.data, StopHandlerData::default());
        assert_eq!(parsed.completed.run.status, HookRunStatus::Failed);
        assert_eq!(
            parsed.completed.run.entries,
            vec![HookOutputEntry {
                kind: HookOutputEntryKind::Error,
                text: "Stop hook returned decision:block without a non-empty reason".to_string(),
            }]
        );
    }

    #[test]
    fn invalid_stdout_fails_instead_of_silently_nooping() {
        let parsed = parse_completed(
            &handler(),
            run_result(Some(0), "not json", ""),
            Some("turn-1".to_string()),
        );

        assert_eq!(parsed.data, StopHandlerData::default());
        assert_eq!(parsed.completed.run.status, HookRunStatus::Failed);
        assert_eq!(
            parsed.completed.run.entries,
            vec![HookOutputEntry {
                kind: HookOutputEntryKind::Error,
                text: "hook returned invalid stop hook JSON output".to_string(),
            }]
        );

        let async_handler = handler_with_async(/*async*/ true);
        let parsed = parse_completed(
            &async_handler,
            run_result(Some(0), "not json", ""),
            Some("turn-1".to_string()),
        );
        assert_eq!(parsed.completed.run.status, HookRunStatus::Completed);
        assert_eq!(parsed.completed.run.entries, Vec::new());
    }

    #[test]
    fn aggregate_results_concatenates_blocking_reasons_in_declaration_order() {
        let aggregate = aggregate_results([
            &StopHandlerData {
                should_stop: false,
                stop_reason: None,
                should_block: true,
                block_reason: Some("first".to_string()),
                should_compact: false,
                continuation_fragments: vec![HookPromptFragment::from_single_hook(
                    "first", "run-1",
                )],
            },
            &StopHandlerData {
                should_stop: false,
                stop_reason: None,
                should_block: true,
                block_reason: Some("second".to_string()),
                should_compact: false,
                continuation_fragments: vec![HookPromptFragment::from_single_hook(
                    "second", "run-2",
                )],
            },
        ]);

        assert_eq!(
            aggregate,
            StopHandlerData {
                should_stop: false,
                stop_reason: None,
                should_block: true,
                block_reason: Some("first\n\nsecond".to_string()),
                should_compact: false,
                continuation_fragments: vec![
                    HookPromptFragment::from_single_hook("first", "run-1"),
                    HookPromptFragment::from_single_hook("second", "run-2"),
                ],
            }
        );
    }

    fn handler() -> ConfiguredHandler {
        handler_with_async(/*async*/ false)
    }

    fn handler_with_async(r#async: bool) -> ConfiguredHandler {
        ConfiguredHandler {
            builtin: false,
            plugin_trust: None,
            event_name: HookEventName::Stop,
            matcher: None,
            timeout_sec: 600,
            status_message: None,
            on_failure: Default::default(),
            include_workspace_roots: false,
            additional_context_limit: Default::default(),
            source_path: test_path_buf("/tmp/hooks.json").abs().into(),
            source: codex_protocol::protocol::HookSource::User,
            display_order: 0,
            kind: crate::engine::ConfiguredHandlerKind::Command {
                command: "echo hook".to_string(),
                r#async,
                env: std::collections::HashMap::new(),
            },
        }
    }

    fn run_result(exit_code: Option<i32>, stdout: &str, stderr: &str) -> HandlerRunResult {
        HandlerRunResult {
            encrypted_context: Vec::new(),
            structured_content: None,
            context_metadata: codex_protocol::models::ContentItemMetadata::harness(),
            started_at: 1,
            completed_at: 2,
            duration_ms: 1,
            exit_code,
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
            error: None,
        }
    }
}

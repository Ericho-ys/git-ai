use super::parse;
use super::{
    AgentPreset, ParsedHookEvent, PostBashCall, PostFileEdit, PreBashCall, PreFileEdit,
    PresetContext, StreamFormat, StreamSource,
};
use crate::authorship::authorship_log_serialization::generate_session_id;
use crate::authorship::working_log::AgentId;
use crate::commands::checkpoint_agent::bash_tool::{self, Agent, ToolClass};
use crate::error::GitAiError;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Qoder CN preset。
///
/// Qoder 的 hook payload 基本复刻了 Claude Code 的 PreToolUse/PostToolUse 结构，
/// 差异主要在工具命名：编辑工具除了 `Write` 还有 `SearchReplace` / `DeleteFile`。
/// transcript 仍是 Claude 风格的 JSONL，因此 transcript 解析复用 `ClaudeJsonl`。
pub struct QoderPreset;

impl AgentPreset for QoderPreset {
    fn parse(&self, hook_input: &str, trace_id: &str) -> Result<Vec<ParsedHookEvent>, GitAiError> {
        let data: serde_json::Value = serde_json::from_str(hook_input)
            .map_err(|e| GitAiError::PresetError(format!("Invalid JSON in hook_input: {}", e)))?;

        let tool_class = parse::optional_str_multi(&data, &["tool_name", "toolName"])
            .map(|name| bash_tool::classify_tool(Agent::Qoder, name))
            // 没有 tool_name 的老 payload 按文件编辑处理，行为与 Claude preset 一致。
            .unwrap_or(ToolClass::FileEdit);
        if tool_class == ToolClass::Skip {
            return Ok(Vec::new());
        }

        let cwd = parse::required_str(&data, "cwd")?;
        let transcript_path = parse::required_str(&data, "transcript_path")?;
        let session_id = parse::optional_str(&data, "session_id")
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                parse::required_file_stem(&data, "transcript_path")
                    .unwrap_or_else(|_| "unknown".to_string())
            });

        let hook_event = parse::optional_str_multi(&data, &["hook_event_name", "hookEventName"]);
        let tool_use_id = parse::str_or_default_multi(&data, &["tool_use_id", "toolUseId"], "bash");

        let is_bash = tool_class == ToolClass::Bash;

        let context = PresetContext {
            agent_id: AgentId {
                tool: "qoder".to_string(),
                id: session_id.clone(),
                model: crate::streams::model_extraction::extract_model(
                    Path::new(transcript_path),
                    crate::streams::sweep::StreamFormat::ClaudeJsonl,
                    None,
                )
                .ok()
                .flatten()
                .unwrap_or_else(|| "unknown".to_string()),
            },
            external_session_id: session_id.clone(),
            trace_id: trace_id.to_string(),
            cwd: PathBuf::from(cwd),
            metadata: HashMap::from([("transcript_path".to_string(), transcript_path.to_string())]),
        };

        let transcript_path_buf = PathBuf::from(transcript_path);
        // Qoder 目前没有 Claude 那样的 subagents/ 目录约定，父会话 ID 交给后续
        // 真机样本补充；这里先置空，避免误判。
        let stream_source = Some(StreamSource {
            path: transcript_path_buf,
            format: StreamFormat::ClaudeJsonl,
            session_id: generate_session_id(&session_id, "qoder"),
            external_session_id: session_id.clone(),
            external_parent_session_id: None,
        });

        let bash_command = parse::bash_command_from_hook_input(&data);
        let event = match (hook_event, is_bash) {
            (Some("PreToolUse"), true) => ParsedHookEvent::PreBashCall(PreBashCall {
                context,
                tool_use_id: tool_use_id.to_string(),
                command: bash_command,
            }),
            (Some("PreToolUse"), false) => ParsedHookEvent::PreFileEdit(PreFileEdit {
                context,
                file_paths: parse::file_paths_from_tool_input(&data, cwd),
                dirty_files: None,
                tool_use_id: Some(tool_use_id.to_string()),
            }),
            (_, true) => ParsedHookEvent::PostBashCall(PostBashCall {
                context,
                tool_use_id: tool_use_id.to_string(),
                command: bash_command,
                stream_source,
            }),
            (_, false) => ParsedHookEvent::PostFileEdit(PostFileEdit {
                context,
                file_paths: parse::file_paths_from_tool_input(&data, cwd),
                dirty_files: None,
                stream_source,
                tool_use_id: Some(tool_use_id.to_string()),
            }),
        };

        Ok(vec![event])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::checkpoint_agent::presets::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn make_qoder_hook_input(event: &str, tool: &str, tool_input: serde_json::Value) -> String {
        json!({
            "transcript_path": "/Users/dev/.qoder-cn/projects/-work/abc123.jsonl",
            "cwd": "/Users/dev/work/repo",
            "hook_event_name": event,
            "tool_name": tool,
            "session_id": "abc123",
            "tool_use_id": "tu-1",
            "tool_input": tool_input
        })
        .to_string()
    }

    #[test]
    fn test_qoder_search_replace_is_file_edit() {
        let input = make_qoder_hook_input(
            "PostToolUse",
            "SearchReplace",
            json!({
                "file_path": "src/main.rs",
                "replacements": [
                    {"original_text": "old", "new_text": "new"}
                ]
            }),
        );
        let events = QoderPreset.parse(&input, "t_test123456789a").unwrap();
        assert_eq!(events.len(), 1);
        match &events[0] {
            ParsedHookEvent::PostFileEdit(e) => {
                assert_eq!(e.context.agent_id.tool, "qoder");
                assert_eq!(
                    e.file_paths,
                    vec![PathBuf::from("/Users/dev/work/repo/src/main.rs")]
                );
            }
            _ => panic!("Expected PostFileEdit"),
        }
    }

    #[test]
    fn test_qoder_delete_file_is_file_edit() {
        let input = make_qoder_hook_input(
            "PostToolUse",
            "DeleteFile",
            json!({"file_path": "src/old.rs"}),
        );
        let events = QoderPreset.parse(&input, "t_test123456789a").unwrap();
        assert!(matches!(
            events.as_slice(),
            [ParsedHookEvent::PostFileEdit(_)]
        ));
    }

    #[test]
    fn test_qoder_write_and_bash() {
        let write = make_qoder_hook_input(
            "PreToolUse",
            "Write",
            json!({"file_path": "src/new.rs"}),
        );
        assert!(matches!(
            QoderPreset.parse(&write, "t_test123456789a").unwrap()[..],
            [ParsedHookEvent::PreFileEdit(_)]
        ));

        let bash = make_qoder_hook_input(
            "PostToolUse",
            "Bash",
            json!({"command": "cargo test"}),
        );
        assert!(matches!(
            QoderPreset.parse(&bash, "t_test123456789a").unwrap()[..],
            [ParsedHookEvent::PostBashCall(_)]
        ));
    }

    #[test]
    fn test_qoder_native_tool_names() {
        for (tool, kind) in [
            ("create_file", "file"),
            ("search_replace", "file"),
            ("delete_file", "file"),
            ("run_in_terminal", "bash"),
        ] {
            let input = make_qoder_hook_input(
                "PostToolUse",
                tool,
                if kind == "bash" {
                    json!({"command": "cargo test"})
                } else {
                    json!({"file_path": "src/main.rs"})
                },
            );
            let events = QoderPreset.parse(&input, "t_test123456789a").unwrap();
            if kind == "bash" {
                assert!(matches!(
                    events.as_slice(),
                    [ParsedHookEvent::PostBashCall(_)]
                ));
            } else {
                assert!(matches!(
                    events.as_slice(),
                    [ParsedHookEvent::PostFileEdit(_)]
                ));
            }
        }
    }

    #[test]
    fn test_qoder_ignores_read_only_tools() {
        for tool in ["Read", "Glob", "Grep", "TodoWrite", "WebSearch", "UnknownTool"] {
            let input = make_qoder_hook_input("PostToolUse", tool, json!({}));
            assert!(
                QoderPreset.parse(&input, "t_test123456789a")
                    .unwrap()
                    .is_empty(),
                "{tool} should be ignored"
            );
        }
    }
}

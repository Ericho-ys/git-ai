use crate::error::GitAiError;
use crate::mdm::hook_installer::{HookCheckResult, HookInstaller, HookInstallerParams};
use crate::mdm::utils::{generate_diff, normalize_windows_path_for_shell, write_atomic};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

const QODER_CHECKPOINT_CMD: &str = "checkpoint qoder --hook-input stdin";
const QODER_CATCH_ALL_MATCHER: &str = "*";

pub struct QoderInstaller;

impl QoderInstaller {
    /// Qoder CN 与国际版可能使用不同目录；优先识别已存在的目录。
    fn existing_settings_dirs() -> Vec<PathBuf> {
        let home = crate::mdm::utils::home_dir();
        [".qoder-cn", ".qoder"]
            .into_iter()
            .map(|dir| home.join(dir))
            .filter(|dir| dir.exists())
            .collect()
    }

    fn default_settings_path() -> PathBuf {
        crate::mdm::utils::home_dir().join(".qoder-cn").join("settings.json")
    }

    fn settings_paths() -> Vec<PathBuf> {
        let existing = Self::existing_settings_dirs();
        if existing.is_empty() {
            vec![Self::default_settings_path()]
        } else {
            existing
                .into_iter()
                .map(|dir| dir.join("settings.json"))
                .collect()
        }
    }

    fn is_qoder_checkpoint_command(cmd: &str) -> bool {
        cmd.contains("git-ai") && cmd.contains("checkpoint qoder")
    }

    /// 兼容本仓库旧外挂桥接（gitai-bridge.sh/.mjs/.cmd），迁移时一并移除。
    fn is_legacy_qoder_bridge_command(cmd: &str) -> bool {
        cmd.contains("gitai-bridge")
    }

    fn is_our_hook_command(cmd: &str) -> bool {
        Self::is_qoder_checkpoint_command(cmd) || Self::is_legacy_qoder_bridge_command(cmd)
    }

    fn hook_status(settings: &Value) -> (bool, bool) {
        let Some(pre_blocks) = settings
            .get("hooks")
            .and_then(|h| h.get("PreToolUse"))
            .and_then(|v| v.as_array())
        else {
            return (false, false);
        };

        let mut installed = false;
        let mut up_to_date = false;
        for block in pre_blocks {
            let is_catch_all = block
                .get("matcher")
                .and_then(|m| m.as_str())
                .map(|m| m == QODER_CATCH_ALL_MATCHER)
                .unwrap_or(false);
            let has_native = block
                .get("hooks")
                .and_then(|h| h.as_array())
                .map(|hooks| {
                    hooks.iter().any(|hook| {
                        hook.get("command")
                            .and_then(|c| c.as_str())
                            .map(Self::is_qoder_checkpoint_command)
                            .unwrap_or(false)
                    })
                })
                .unwrap_or(false);
            if has_native {
                installed = true;
                if is_catch_all {
                    up_to_date = true;
                }
            }
        }
        (installed, up_to_date)
    }

    fn install_hooks_at(
        settings_path: &Path,
        params: &HookInstallerParams,
        dry_run: bool,
    ) -> Result<Option<String>, GitAiError> {
        if let Some(dir) = settings_path.parent() {
            fs::create_dir_all(dir)?;
        }

        let existing_content = if settings_path.exists() {
            fs::read_to_string(settings_path)?
        } else {
            String::new()
        };

        let existing: Value = if existing_content.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&existing_content)?
        };

        let binary_path_str = normalize_windows_path_for_shell(&params.binary_path);
        let desired_cmd = format!("{} {}", binary_path_str, QODER_CHECKPOINT_CMD);

        let mut merged = existing.clone();
        let mut hooks_obj = merged.get("hooks").cloned().unwrap_or_else(|| json!({}));

        for hook_type in ["PreToolUse", "PostToolUse"] {
            let mut hook_type_array = hooks_obj
                .get(hook_type)
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();

            // 迁移：先清掉旧 git-ai / bridge 在非 catch-all 分组里的残留。
            let mut emptied = vec![false; hook_type_array.len()];
            for (i, block) in hook_type_array.iter_mut().enumerate() {
                let is_catch_all = block
                    .get("matcher")
                    .and_then(|m| m.as_str())
                    .map(|m| m == QODER_CATCH_ALL_MATCHER)
                    .unwrap_or(false);
                if !is_catch_all
                    && let Some(hooks) = block.get_mut("hooks").and_then(|h| h.as_array_mut())
                {
                    let before = hooks.len();
                    hooks.retain(|hook| {
                        hook.get("command")
                            .and_then(|c| c.as_str())
                            .map(|cmd| !Self::is_our_hook_command(cmd))
                            .unwrap_or(true)
                    });
                    if hooks.is_empty() && before > 0 {
                        emptied[i] = true;
                    }
                }
            }
            let mut idx = 0;
            hook_type_array.retain(|_| {
                let remove = emptied[idx];
                idx += 1;
                !remove
            });

            // 找到或创建 catch-all 分组。
            let catch_all_idx = hook_type_array
                .iter()
                .position(|b| {
                    b.get("matcher")
                        .and_then(|m| m.as_str())
                        .map(|m| m == QODER_CATCH_ALL_MATCHER)
                        .unwrap_or(false)
                })
                .unwrap_or_else(|| {
                    hook_type_array.push(json!({
                        "matcher": QODER_CATCH_ALL_MATCHER,
                        "hooks": []
                    }));
                    hook_type_array.len() - 1
                });

            let mut hooks_array = hook_type_array[catch_all_idx]
                .get("hooks")
                .and_then(|h| h.as_array())
                .cloned()
                .unwrap_or_default();

            // 保留用户自己的 hook，只替换我们的旧 hook。
            hooks_array.retain(|hook| {
                hook.get("command")
                    .and_then(|c| c.as_str())
                    .map(|cmd| !Self::is_our_hook_command(cmd))
                    .unwrap_or(true)
            });

            hooks_array.push(json!({
                "type": "command",
                "command": desired_cmd
            }));

            if let Some(block) = hook_type_array[catch_all_idx].as_object_mut() {
                block.insert("hooks".to_string(), Value::Array(hooks_array));
            }

            if let Some(obj) = hooks_obj.as_object_mut() {
                obj.insert(hook_type.to_string(), Value::Array(hook_type_array));
            }
        }

        if let Some(root) = merged.as_object_mut() {
            root.insert("hooks".to_string(), hooks_obj);
        }

        if existing == merged {
            return Ok(None);
        }

        let new_content = serde_json::to_string_pretty(&merged)?;
        let diff_output = generate_diff(settings_path, &existing_content, &new_content);
        if !dry_run {
            write_atomic(settings_path, new_content.as_bytes())?;
        }
        Ok(Some(diff_output))
    }

    fn uninstall_hooks_at(
        settings_path: &Path,
        dry_run: bool,
    ) -> Result<Option<String>, GitAiError> {
        if !settings_path.exists() {
            return Ok(None);
        }

        let existing_content = fs::read_to_string(settings_path)?;
        let existing: Value = serde_json::from_str(&existing_content)?;
        let mut merged = existing.clone();
        let Some(mut hooks_obj) = merged.get("hooks").cloned() else {
            return Ok(None);
        };

        let mut changed = false;
        for hook_type in ["PreToolUse", "PostToolUse"] {
            if let Some(arr) = hooks_obj.get_mut(hook_type).and_then(|v| v.as_array_mut()) {
                for block in arr.iter_mut() {
                    if let Some(hooks) = block.get_mut("hooks").and_then(|h| h.as_array_mut()) {
                        let before = hooks.len();
                        hooks.retain(|hook| {
                            hook.get("command")
                                .and_then(|c| c.as_str())
                                .map(|cmd| !Self::is_our_hook_command(cmd))
                                .unwrap_or(true)
                        });
                        changed |= hooks.len() != before;
                    }
                }
            }
        }

        if !changed {
            return Ok(None);
        }

        if let Some(root) = merged.as_object_mut() {
            root.insert("hooks".to_string(), hooks_obj);
        }

        let new_content = serde_json::to_string_pretty(&merged)?;
        let diff_output = generate_diff(settings_path, &existing_content, &new_content);
        if !dry_run {
            write_atomic(settings_path, new_content.as_bytes())?;
        }
        Ok(Some(diff_output))
    }
}

impl HookInstaller for QoderInstaller {
    fn name(&self) -> &str {
        "Qoder"
    }

    fn id(&self) -> &str {
        "qoder"
    }

    fn check_hooks(&self, _params: &HookInstallerParams) -> Result<HookCheckResult, GitAiError> {
        let settings_paths = Self::settings_paths();
        let tool_installed = settings_paths.iter().any(|p| {
            p.parent().map(|d| d.exists()).unwrap_or(false)
        });

        if !tool_installed {
            return Ok(HookCheckResult {
                tool_installed: false,
                hooks_installed: false,
                hooks_up_to_date: false,
            });
        }

        for path in settings_paths {
            if !path.exists() {
                continue;
            }
            let content = fs::read_to_string(&path)?;
            let settings: Value = serde_json::from_str(&content).unwrap_or_else(|_| json!({}));
            let (installed, up_to_date) = Self::hook_status(&settings);
            if installed {
                return Ok(HookCheckResult {
                    tool_installed: true,
                    hooks_installed: true,
                    hooks_up_to_date: up_to_date,
                });
            }
        }

        Ok(HookCheckResult {
            tool_installed: true,
            hooks_installed: false,
            hooks_up_to_date: false,
        })
    }

    fn install_hooks(
        &self,
        params: &HookInstallerParams,
        dry_run: bool,
    ) -> Result<Option<String>, GitAiError> {
        let mut diffs = Vec::new();
        for path in Self::settings_paths() {
            if let Some(diff) = Self::install_hooks_at(&path, params, dry_run)? {
                diffs.push(diff);
            }
        }
        if diffs.is_empty() {
            Ok(None)
        } else {
            Ok(Some(diffs.join("\n")))
        }
    }

    fn uninstall_hooks(
        &self,
        _params: &HookInstallerParams,
        dry_run: bool,
    ) -> Result<Option<String>, GitAiError> {
        let mut diffs = Vec::new();
        for path in Self::settings_paths() {
            if let Some(diff) = Self::uninstall_hooks_at(&path, dry_run)? {
                diffs.push(diff);
            }
        }
        if diffs.is_empty() {
            Ok(None)
        } else {
            Ok(Some(diffs.join("\n")))
        }
    }

    fn process_names(&self) -> Vec<&str> {
        vec!["Qoder", "Qoder CN"]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_qoder_checkpoint_command() {
        assert!(QoderInstaller::is_qoder_checkpoint_command(
            "/usr/local/bin/git-ai checkpoint qoder --hook-input stdin"
        ));
        assert!(!QoderInstaller::is_qoder_checkpoint_command(
            "/usr/local/bin/git-ai checkpoint claude --hook-input stdin"
        ));
    }

    #[test]
    fn test_legacy_bridge_detection() {
        assert!(QoderInstaller::is_legacy_qoder_bridge_command(
            "/Users/me/.git-ai/bin/gitai-bridge.sh"
        ));
    }

    #[test]
    fn test_hook_status() {
        let settings = json!({
            "hooks": {
                "PreToolUse": [{
                    "matcher": "*",
                    "hooks": [{"type":"command","command":"/usr/local/bin/git-ai checkpoint qoder --hook-input stdin"}]
                }]
            }
        });
        assert_eq!(QoderInstaller::hook_status(&settings), (true, true));
    }

    #[test]
    fn test_install_hooks_at_preserves_user_hooks_and_replaces_bridge() {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join("settings.json");
        std::fs::write(
            &settings_path,
            r#"{
  "enabledPlugins": {"x": true},
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "*",
        "hooks": [
          {"type":"command","command":"/old/.git-ai/bin/gitai-bridge.sh"},
          {"type":"command","command":"echo user-pre"}
        ]
      }
    ],
    "PostToolUse": [
      {
        "matcher": "*",
        "hooks": [
          {"type":"command","command":"echo user-post"}
        ]
      }
    ]
  }
}"#,
        )
        .unwrap();

        let params = HookInstallerParams {
            binary_path: PathBuf::from("/usr/local/bin/git-ai"),
        };
        let diff = QoderInstaller::install_hooks_at(&settings_path, &params, false)
            .unwrap()
            .expect("should produce a diff");
        assert!(diff.contains("checkpoint qoder"));

        let value: Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        let pre = value
            .pointer("/hooks/PreToolUse/0/hooks")
            .and_then(|v| v.as_array())
            .unwrap();
        assert!(pre.iter().any(|h| h
            .get("command")
            .and_then(|c| c.as_str())
            .map(|c| c == "echo user-pre")
            .unwrap_or(false)));
        assert!(pre.iter().any(|h| h
            .get("command")
            .and_then(|c| c.as_str())
            .map(|c| c.contains("checkpoint qoder"))
            .unwrap_or(false)));
        assert!(!pre.iter().any(|h| h
            .get("command")
            .and_then(|c| c.as_str())
            .map(|c| c.contains("gitai-bridge"))
            .unwrap_or(false)));

        let post = value
            .pointer("/hooks/PostToolUse/0/hooks")
            .and_then(|v| v.as_array())
            .unwrap();
        assert!(post.iter().any(|h| h
            .get("command")
            .and_then(|c| c.as_str())
            .map(|c| c == "echo user-post")
            .unwrap_or(false)));
    }

    #[test]
    fn test_uninstall_hooks_at_removes_only_ours() {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join("settings.json");
        std::fs::write(
            &settings_path,
            r#"{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "*",
        "hooks": [
          {"type":"command","command":"/usr/local/bin/git-ai checkpoint qoder --hook-input stdin"},
          {"type":"command","command":"echo user-pre"}
        ]
      }
    ]
  }
}"#,
        )
        .unwrap();

        QoderInstaller::uninstall_hooks_at(&settings_path, false)
            .unwrap()
            .expect("should produce a diff");
        let value: Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        let pre = value
            .pointer("/hooks/PreToolUse/0/hooks")
            .and_then(|v| v.as_array())
            .unwrap();
        assert!(pre.iter().any(|h| h
            .get("command")
            .and_then(|c| c.as_str())
            .map(|c| c == "echo user-pre")
            .unwrap_or(false)));
        assert!(!pre.iter().any(|h| h
            .get("command")
            .and_then(|c| c.as_str())
            .map(|c| c.contains("git-ai"))
            .unwrap_or(false)));
    }
}

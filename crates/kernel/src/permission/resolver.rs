use super::level::Level;
use crate::tools::{
    GLOB_TOOL_NAME, GREP_TOOL_NAME, READ_TOOL_NAME, REMINDER_TOOL_NAME, RUN_CODE_TOOL_NAME,
    SHELL_TOOL_NAME, WEBSEARCH_TOOL_NAME,
};
use serde_json::Value;

/// 权限级别解析的唯一收口：工具自声明优先（外挂 manifest 的 level，
/// 经 `Tool::level` 传入），查不到才落内建名表（内建语义稳定、外挂与
/// 内建不撞名由 spawn 合并保证）。
pub fn resolve_level(declared: Option<Level>, tool_name: &str, args: &Value) -> Level {
    if let Some(level) = declared {
        return level;
    }
    match tool_name {
        // 只读工具 - Safe
        READ_TOOL_NAME | GLOB_TOOL_NAME | GREP_TOOL_NAME | REMINDER_TOOL_NAME
        | WEBSEARCH_TOOL_NAME => Level::Safe,
        SHELL_TOOL_NAME | RUN_CODE_TOOL_NAME => ToolLevelResolver::resolve_bash_level(args),
        _ => Level::Caution,
    }
}

/// 判定工具危险级别（无状态，可全局共享）
pub struct ToolLevelResolver;

impl ToolLevelResolver {
    /// 根据工具名称和参数解析危险级别
    pub fn resolve(tool_name: &str, args: &Value) -> Level {
        resolve_level(None, tool_name, args)
    }

    /// 解析「可执行文本」的危险级别：shell 取 `command`，run_code 取
    /// `source`（python 源码同样能跑 `os.system("git push ...")`，
    /// 与 shell 同一套 dangerous-pattern 扫描——子串命中可能误伤源码
    /// 字符串字面量，那是保守方向，只影响审批级别）。
    fn resolve_bash_level(args: &Value) -> Level {
        const DANGEROUS_PATTERNS: &[&str] = &[
            // Git 危险操作 (推送、强制推送、破坏性重置)
            "git push",
            "git reset --hard",
            "git clean",
            "git checkout -f",
            "git merge ",
            "git rebase ",
            "git revert ",
            "git cherry-pick ",
            // 文件系统破坏性操作
            "rm ",
            "rmdir ",
            // 磁盘/分区操作
            "mkfs.",
            "mkfs ",
            "dd if=",
            "dd of=",
            "fdisk ",
            "parted ",
            // 权限提升
            "sudo ",
            "su -",
            "su root",
            // 管道执行远程脚本 (极其危险)
            "| sh",
            "| bash",
            "| zsh",
            "| /bin/sh",
            "| /bin/bash",
            // Docker 破坏性操作
            "docker system prune",
            "docker rmi",
            "docker rm -f",
            "docker rm --force",
            // kubectl 破坏性操作
            "kubectl delete",
            "kubectl apply",
            // 系统关机/重启
            "shutdown ",
            "reboot",
            "poweroff",
            "halt",
            // 系统服务管理 (可能影响系统稳定性)
            "systemctl stop",
            "systemctl restart",
            "systemctl disable",
            "service ",
            // 包管理器 (修改系统状态)
            "apt install",
            "apt remove",
            "apt purge",
            "yum install",
            "yum remove",
            "dnf install",
            "dnf remove",
            "pacman -S",
            "pacman -R",
            "brew install",
            "brew uninstall",
        ];
        let cmd = args
            .get("command")
            .or_else(|| args.get("source"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let cmd_lower = cmd.to_lowercase();

        for pattern in DANGEROUS_PATTERNS {
            if cmd_lower.contains(pattern) {
                return Level::Dangerous;
            }
        }
        Level::Caution
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declared_level_wins_over_default_caution() {
        // 外挂声明 dangerous 必须生效（此前的死字段会被静默降档为 caution）。
        assert_eq!(
            resolve_level(Some(Level::Dangerous), "danger_op", &Value::Null),
            Level::Dangerous
        );
        assert_eq!(
            resolve_level(Some(Level::Safe), "safe_lookup", &Value::Null),
            Level::Safe
        );
    }

    #[test]
    fn builtin_table_unaffected_by_declared() {
        // 内建不携带自声明（`Tool::level` 默认 None），名表语义不变。
        assert_eq!(
            resolve_level(None, READ_TOOL_NAME, &Value::Null),
            Level::Safe
        );
        assert_eq!(
            resolve_level(None, "unknown_tool", &Value::Null),
            Level::Caution
        );
    }

    #[test]
    fn run_code_scans_source_like_shell_command() {
        // run_code 与 shell 同一信任级：普通源码 Caution，命中
        // dangerous pattern（哪怕在字符串字面量里）升 Dangerous。
        assert_eq!(
            resolve_level(None, RUN_CODE_TOOL_NAME, &Value::Null),
            Level::Caution
        );
        let benign = serde_json::json!({"source": "print(sum(range(10)))"});
        assert_eq!(
            resolve_level(None, RUN_CODE_TOOL_NAME, &benign),
            Level::Caution
        );
        let hostile = serde_json::json!({"source": "import os; os.system('git push')"});
        assert_eq!(
            resolve_level(None, RUN_CODE_TOOL_NAME, &hostile),
            Level::Dangerous
        );
    }
}

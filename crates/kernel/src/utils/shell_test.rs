use super::{detect_impl, kind_from_name, Platform, ShellKind};
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// 伪造一个文件系统视图：`files` 里的路径「存在」。
fn fake_fs(files: &[&str]) -> impl Fn(&Path) -> bool {
    let set: HashSet<PathBuf> = files.iter().map(PathBuf::from).collect();
    move |p: &Path| set.contains(p)
}

fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
    let map: std::collections::HashMap<String, OsString> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), OsString::from(v)))
        .collect();
    move |key| map.get(key).cloned()
}

#[test]
fn kind_inference_from_filename() {
    for (name, kind) in [
        ("bash", ShellKind::Posix),
        ("sh", ShellKind::Posix),
        ("zsh", ShellKind::Posix),
        ("pwsh", ShellKind::PowerShell),
        ("powershell", ShellKind::PowerShell),
        ("cmd", ShellKind::Cmd),
        ("bash.exe", ShellKind::Posix),
        ("pwsh.exe", ShellKind::PowerShell),
        ("CMD.EXE", ShellKind::Cmd), // 大小写不敏感（Windows 文件名习惯）
    ] {
        assert_eq!(kind_from_name(Path::new(name)), kind, "{name}");
    }
}

#[test]
fn unix_prefers_path_bash_then_known_paths_then_sh() {
    // PATH 里有 bash。
    let shell = detect_impl(
        Platform::Unix,
        None,
        &env_of(&[("PATH", "/usr/bin:/bin")]),
        &fake_fs(&["/usr/bin/bash", "/bin/sh"]),
        &|_| true,
    );
    assert_eq!(shell.path, PathBuf::from("/usr/bin/bash"));
    assert_eq!(shell.kind, ShellKind::Posix);

    // PATH 没有 bash，走 /bin/bash。
    let shell = detect_impl(
        Platform::Unix,
        None,
        &env_of(&[("PATH", "/usr/bin")]),
        &fake_fs(&["/bin/bash", "/bin/sh"]),
        &|_| true,
    );
    assert_eq!(shell.path, PathBuf::from("/bin/bash"));

    // 精简容器（无 bash）：回退 sh。
    let shell = detect_impl(
        Platform::Unix,
        None,
        &env_of(&[("PATH", "/usr/bin")]),
        &fake_fs(&["/bin/sh"]),
        &|_| true,
    );
    assert_eq!(shell.path, PathBuf::from("/bin/sh"));
}

#[test]
fn unix_override_wins() {
    let shell = detect_impl(
        Platform::Unix,
        Some(OsString::from("/opt/homebrew/bin/bash")),
        &env_of(&[]),
        &fake_fs(&[]),
        &|_| true,
    );
    assert_eq!(shell.path, PathBuf::from("/opt/homebrew/bin/bash"));
    assert_eq!(shell.kind, ShellKind::Posix);
}

#[test]
fn windows_excludes_wsl_bash_from_path() {
    // PATH 里只有 WSL 的 bash.exe：必须跳过，落到下一档。
    let shell = detect_impl(
        Platform::Windows,
        None,
        &env_of(&[
            ("PATH", r"C:\Windows\System32;C:\Tools"),
            ("SystemRoot", r"C:\Windows"),
        ]),
        &fake_fs(&[
            r"C:\Windows\System32\bash.exe",
            r"C:\Windows\System32\cmd.exe",
        ]),
        &|_| true,
    );
    assert_eq!(shell.kind, ShellKind::Cmd, "WSL bash must be excluded");

    // PATH 里另有真正的 Git Bash：正常选中。
    let shell = detect_impl(
        Platform::Windows,
        None,
        &env_of(&[
            ("PATH", r"C:\Windows\System32;C:\Program Files\Git\bin"),
            ("SystemRoot", r"C:\Windows"),
        ]),
        &fake_fs(&[
            r"C:\Windows\System32\bash.exe",
            r"C:\Program Files\Git\bin\bash.exe",
        ]),
        &|_| true,
    );
    assert_eq!(shell.kind, ShellKind::Posix);
    assert_eq!(
        shell.path,
        PathBuf::from(r"C:\Program Files\Git\bin\bash.exe")
    );
}

#[test]
fn windows_falls_back_through_git_bash_pwsh_powershell_cmd() {
    // Git Bash 经 ProgramFiles 命中。
    let shell = detect_impl(
        Platform::Windows,
        None,
        &env_of(&[
            ("PATH", r"C:\Windows\System32"),
            ("SystemRoot", r"C:\Windows"),
            ("ProgramFiles", r"C:\Program Files"),
        ]),
        &fake_fs(&[r"C:\Program Files\Git\bin\bash.exe"]),
        &|_| true,
    );
    assert_eq!(shell.kind, ShellKind::Posix);

    // 无 bash：pwsh。
    let shell = detect_impl(
        Platform::Windows,
        None,
        &env_of(&[
            ("PATH", r"C:\Windows\System32"),
            ("SystemRoot", r"C:\Windows"),
            ("ProgramFiles", r"C:\Program Files"),
        ]),
        &fake_fs(&[r"C:\Program Files\PowerShell\7\pwsh.exe"]),
        &|_| true,
    );
    assert_eq!(shell.kind, ShellKind::PowerShell);

    // 只有 Windows PowerShell。
    let shell = detect_impl(
        Platform::Windows,
        None,
        &env_of(&[
            ("PATH", r"C:\Windows\System32"),
            ("SystemRoot", r"C:\Windows"),
        ]),
        &fake_fs(&[r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"]),
        &|_| true,
    );
    assert_eq!(shell.kind, ShellKind::PowerShell);

    // 啥都没有：cmd.exe 兜底（System32 已知路径）。
    let shell = detect_impl(
        Platform::Windows,
        None,
        &env_of(&[
            ("PATH", r"C:\Windows\System32"),
            ("SystemRoot", r"C:\Windows"),
        ]),
        &fake_fs(&[r"C:\Windows\System32\cmd.exe"]),
        &|_| true,
    );
    assert_eq!(shell.kind, ShellKind::Cmd);

    // 连 SystemRoot 都没有（异常环境）：裸名 cmd.exe 兜底。
    let shell = detect_impl(
        Platform::Windows,
        None,
        &env_of(&[]),
        &fake_fs(&[]),
        &|_| true,
    );
    assert_eq!(shell.kind, ShellKind::Cmd);
    assert_eq!(shell.path, PathBuf::from("cmd.exe"));
}

#[test]
fn windows_override_wins_and_infers_kind() {
    let shell = detect_impl(
        Platform::Windows,
        Some(OsString::from(r"D:\tools\pwsh.exe")),
        &env_of(&[]),
        &fake_fs(&[]),
        &|_| true,
    );
    assert_eq!(shell.kind, ShellKind::PowerShell);
}

#[test]
fn windows_system32_exclusion_tolerates_non_ascii_path_dirs() {
    // PATH 里混有非 ASCII 目录（中文 Windows 的用户目录很常见）：前缀
    // 判断不能 panic（字节切片落在字符边界中间），也不能误判排除。
    let shell = detect_impl(
        Platform::Windows,
        None,
        &env_of(&[
            ("PATH", r"C:\用户\tools;C:\Windows\System32"),
            ("SystemRoot", r"C:\Windows"),
        ]),
        &fake_fs(&[r"C:\用户\tools\bash.exe", r"C:\Windows\System32\cmd.exe"]),
        &|_| true,
    );
    assert_eq!(shell.kind, ShellKind::Posix);
    assert_eq!(shell.path, PathBuf::from(r"C:\用户\tools\bash.exe"));
}

#[test]
fn leading_args_and_wrapping_per_kind() {
    use super::AgentShell;
    let mk = |kind, path| AgentShell {
        kind,
        path: PathBuf::from(path),
    };

    let posix = mk(ShellKind::Posix, "/bin/bash");
    assert_eq!(posix.leading_args(), &["-c"]);
    assert_eq!(posix.wrap_command("ls -la"), "ls -la");

    let ps = mk(ShellKind::PowerShell, "pwsh.exe");
    assert_eq!(
        ps.leading_args(),
        &["-NoProfile", "-NonInteractive", "-Command"]
    );
    let ps_wrapped = ps.wrap_command("ls");
    assert!(ps_wrapped.starts_with("[Console]::OutputEncoding="));
    // 管道文本传给原生程序按 $OutputEncoding 编码（默认 US-ASCII，
    // 中文变 ?）；stdin 按 InputEncoding 解码。三个都必须设。
    assert!(
        ps_wrapped.contains("[Console]::InputEncoding="),
        "{ps_wrapped}"
    );
    assert!(ps_wrapped.contains("$OutputEncoding="), "{ps_wrapped}");
    // -Command 不传播 native 命令退出码：必须显式 exit；exit 另起
    // 一行，命令末行的 `#` 注释吞不掉它。
    assert!(ps_wrapped.ends_with("\nexit $LASTEXITCODE"), "{ps_wrapped}");

    let cmd = mk(ShellKind::Cmd, "cmd.exe");
    assert_eq!(cmd.leading_args(), &["/D", "/C"]);
    assert_eq!(cmd.wrap_command("dir"), "chcp 65001 >nul & dir");
}

#[test]
fn powershell_wrap_exit_survives_trailing_comment() {
    // 命令末行以 `#` 注释结尾：PowerShell 注释持续到行尾，若 exit
    // 与命令同行会被吞掉（失败命令误报成功）；exit 必须独占末行。
    let ps = super::AgentShell {
        kind: ShellKind::PowerShell,
        path: PathBuf::from("pwsh.exe"),
    };
    let wrapped = ps.wrap_command("git push origin main # 发布");
    let last_line = wrapped.rsplit('\n').next().unwrap();
    assert_eq!(last_line, "exit $LASTEXITCODE", "{wrapped}");
}

#[test]
fn windows_skips_impostor_bash_via_probe() {
    // PATH 第一个是冒名 bash（Scoop busybox shim 之类：存在但对实战
    // 同型的嵌套引号命令创建进程失败），第二个是真 Git Bash：
    // probe 毙掉冒名者后落到真身（2026-09-11 Windows 实测场景）。
    let probe = |s: &super::AgentShell| s.path != Path::new(r"C:\Users\x\scoop\shims\bash.exe");
    let shell = detect_impl(
        Platform::Windows,
        None,
        &env_of(&[
            ("PATH", r"C:\Users\x\scoop\shims;C:\Program Files\Git\bin"),
            ("SystemRoot", r"C:\Windows"),
        ]),
        &fake_fs(&[
            r"C:\Users\x\scoop\shims\bash.exe",
            r"C:\Program Files\Git\bin\bash.exe",
            r"C:\Windows\System32\cmd.exe",
        ]),
        &probe,
    );
    assert_eq!(shell.kind, ShellKind::Posix);
    assert_eq!(
        shell.path,
        PathBuf::from(r"C:\Program Files\Git\bin\bash.exe")
    );
}

#[test]
fn windows_all_impostors_fall_through_to_cmd() {
    // bash/pwsh/powershell 全被 probe 毙：落 cmd 兜底（cmd 候选经
    // probe 验证为真身）。
    let probe = |s: &super::AgentShell| s.kind == ShellKind::Cmd;
    let shell = detect_impl(
        Platform::Windows,
        None,
        &env_of(&[
            ("PATH", r"C:\Shims;C:\Windows\System32"),
            ("SystemRoot", r"C:\Windows"),
        ]),
        &fake_fs(&[
            r"C:\Shims\bash.exe",
            r"C:\Shims\pwsh.exe",
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
            r"C:\Windows\System32\cmd.exe",
        ]),
        &probe,
    );
    assert_eq!(shell.kind, ShellKind::Cmd);
    assert_eq!(shell.path, PathBuf::from(r"C:\Windows\System32\cmd.exe"));
}

#[test]
fn windows_override_failing_probe_falls_back_to_detection() {
    // YOMI_SHELL 指向的 shim 跑不过实战探针（冒名 bash）：不能直接采用，
    // 落回正常探测链。
    let shell = detect_impl(
        Platform::Windows,
        Some(OsString::from(r"D:\tools\bash.exe")),
        &env_of(&[("PATH", r"C:\Tools")]),
        &fake_fs(&[r"D:\tools\bash.exe", r"C:\Tools\pwsh.exe"]),
        &|candidate| candidate.path != std::path::Path::new(r"D:\tools\bash.exe"),
    );
    assert_eq!(shell.kind, ShellKind::PowerShell);
    assert_eq!(shell.path, PathBuf::from(r"C:\Tools\pwsh.exe"));
}

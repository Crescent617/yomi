#!/usr/bin/env python3
"""Release pipeline: encode the yomi-dev skill's release.md checklist.

Judgment stays with the human/agent (review approval, changelog wording,
evaporation consent); this script executes and verifies every mechanical step
so nothing is skipped or misreported (watch EOF, half-rich PATH, stale tag CI).

Commands:
  check     Pre-flight: dirty files, version/tag state, active cron roster.
  bump      Verify changelog structure, then bump-version.py + release commit.
  publish   Re-run just ci at HEAD, tag v<X>, push main + tag.
  wait-ci   Poll the Release-workflow run to a verified terminal state.
  land      brew upgrade, restart (rich PATH), version checks, self-check cron.

Exit codes: 0 ok; 1 step failed; 2 precondition refused (needs a flag/decision).
"""

import argparse
import json
import re
import subprocess
import sys
import time
from datetime import datetime, timedelta
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
# 富 PATH：重启 daemon 的 shell 必须能找到 nix profile 里的 rg/cargo 等
# （半富 PATH 曾让生产 grep 工具残废 20 分钟，2026-08-25）。
RICH_PATH = "/etc/profiles/per-user/hrli/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"
CI_TIMEOUT_S = 40 * 60
EVAPORATION_WINDOW_MIN = 10


def run(cmd, *, cwd=ROOT, env=None, capture=True, check=True, shell=False):
    merged_env = None
    if env:
        import os

        merged_env = {**os.environ, **env}
    result = subprocess.run(
        cmd,
        cwd=cwd,
        env=merged_env,
        shell=shell,
        text=True,
        stdout=subprocess.PIPE if capture else None,
        stderr=subprocess.STDOUT if capture else None,
    )
    if check and result.returncode != 0:
        out = result.stdout or ""
        print(out[-3000:])
        print(f"!! 命令失败（exit {result.returncode}）: {cmd}", file=sys.stderr)
        sys.exit(1)
    return result


def current_version():
    cargo = (ROOT / "Cargo.toml").read_text()
    m = re.search(r'^version\s*=\s*"([0-9]+\.[0-9]+\.[0-9]+)"', cargo, re.M)
    if not m:
        sys.exit("Cargo.toml 里找不到版本号")
    return m.group(1)


def tag_exists(version):
    return (
        subprocess.run(
            ["git", "rev-parse", f"v{version}"],
            cwd=ROOT,
            capture_output=True,
        ).returncode
        == 0
    )


def cmd_check(_args):
    dirty = run(["git", "status", "--short"]).stdout.strip()
    print("== 工作区未提交文件（发版只 add 明确路径，以下不会被带进 release commit）==")
    print(dirty or "（干净）")
    if dirty and any(
        line[3:].split("/")[-1] in ("CHANGELOG.md", "Cargo.toml", "Cargo.lock")
        for line in dirty.splitlines()
    ):
        print("!! CHANGELOG/Cargo 有未提交改动，bump 会撞车，先处理")

    version = current_version()
    print(f"\n== 版本 ==\nv{version} " + ("tag 已存在，需 bump" if tag_exists(version) else "tag 未占用"))

    print("\n== 在途 cron 班（STATUS=active；重启会蒸发窗口内在途班）==")
    roster = run(["yomi", "cron", "list"]).stdout
    active = [line for line in roster.splitlines() if " active " in f" {line} "]
    print("\n".join(active) if active else "（无 active 班）")
    print(f"\n本机时间 {datetime.now():%H:%M %z}（排 cron 用本机时区）")


def bump_expected(level, version):
    major, minor, patch = (int(x) for x in version.split("."))
    if level == "major":
        return f"{major + 1}.0.0"
    if level == "minor":
        return f"{major}.{minor + 1}.0"
    return f"{major}.{minor}.{patch + 1}"


def cmd_bump(args):
    version = current_version()
    expected = bump_expected(args.level, version)
    changelog = (ROOT / "CHANGELOG.md").read_text()
    sections = re.findall(r"^## \[([^\]]+)\] - (\d{4}-\d{2}-\d{2})", changelog, re.M)
    if not sections or sections[0][0] != expected:
        print(
            f"!! CHANGELOG 顶部缺少 [{expected}] - <日期> section"
            "（轮转是手工做的：把 [Unreleased] 改名为目标版本，其上重开空的"
            " [Unreleased]；bump 前先写好本节内容）",
            file=sys.stderr,
        )
        sys.exit(2)
    versions = [s[0] for s in sections]
    if versions != sorted(versions, key=lambda v: [int(x) for x in v.split(".")], reverse=True):
        print("!! CHANGELOG 版本号未严格倒序", file=sys.stderr)
        sys.exit(2)
    body = changelog.split(f"## [{expected}]")[1].split("## [")[1]
    if not re.search(r"^### (Added|Changed|Fixed|Removed)", body, re.M):
        print("!! 新版本 section 没有任何条目", file=sys.stderr)
        sys.exit(2)

    run([sys.executable, str(ROOT / "scripts" / "bump-version.py"), "--level", args.level])
    # 与 bump-version.py 的 FILES 清单保持同步（漏 tauri.conf/gui package
    # 两处曾让 release commit 缺文件、tag 内嵌旧版本，v0.13.43 踩过）。
    run(["git", "add", "CHANGELOG.md", "Cargo.toml", "Cargo.lock",
         "crates/gui/tauri.conf.json",
         "crates/gui/package.json", "crates/gui/package-lock.json",
         "crates/gui/frontend/package.json", "crates/gui/frontend/package-lock.json"])
    new = current_version()
    run(["git", "commit", "-m", f"chore(release): v{new}"])
    print(f"已提交 chore(release): v{new}——注意：与功能改动分开提交的约定已满足"
          "（功能 commit 应已在之前落地）")


def cmd_publish(args):
    version = current_version()
    if tag_exists(version):
        sys.exit(f"tag v{version} 已存在，先 bump")
    if not args.skip_ci:
        # 门禁：打 tag 前在 HEAD 本地复跑全量 CI（tag CI 无 fmt gate，
        # "tag CI 绿"≠"HEAD 干净"）。
        run(["just", "ci"], capture=False)
    else:
        print("--skip-ci：跳过 HEAD 本地 just ci（须已确认全绿）")

    run(["git", "tag", "-a", f"v{version}", "-m", f"Release v{version}"])
    push = run(["git", "push", "origin", "main"], check=False)
    if push.returncode != 0:
        print("push main 被拒（多半并行发版撞车）。尝试 rebase 恢复……")
        run(["git", "fetch", "origin"])
        rebase = run(["git", "rebase", "origin", "main"], check=False)
        if rebase.returncode != 0:
            print("!! rebase 冲突。按 release.md 第 5 节手工恢复：\n"
                  "   git rebase --abort; git reset --hard origin/main\n"
                  "   git cherry-pick <功能 commit>；重跑 bump；本地 tag "
                  f"v{version} 删除后从远端拉回同名 tag", file=sys.stderr)
            sys.exit(1)
        run(["git", "push", "origin", "main"])
    run(["git", "push", "origin", f"v{version}"])
    print(f"v{version} 已推送。下一步：{sys.argv[0]} wait-ci")


def latest_release_run(version):
    out = run([
        "gh", "run", "list", "--workflow", "release.yml", "--limit", "5",
        "--json", "databaseId,workflowName,headBranch",
    ]).stdout
    for item in json.loads(out):
        if item["workflowName"] == "Release":
            return item["databaseId"]
    sys.exit("找不到 Release workflow 的 run（gh run list 为空？）")


def cmd_wait_ci(_args):
    version = current_version()
    run_id = latest_release_run(version)
    print(f"watching run {run_id}（轮询 gh run view；watch 有 EOF 假死前科，不用）")
    deadline = time.time() + CI_TIMEOUT_S
    while time.time() < deadline:
        out = run(
            ["gh", "run", "view", str(run_id), "--json", "status,conclusion"],
            check=False,
        ).stdout
        if not out.strip():
            # 代理下 gh 偶发 EOF/TLS 超时（watch 假死同因），重试不退出。
            time.sleep(60)
            continue
        try:
            state = json.loads(out)
        except json.JSONDecodeError:
            # gh 把错误写进 stdout（stderr 已合并）：非 JSON 一律当瞬时故障重试。
            time.sleep(60)
            continue
        if state["status"] == "completed":
            print(f"conclusion={state['conclusion']}")
            if state["conclusion"] != "success":
                run(["gh", "run", "view", str(run_id), "--log-failed"], capture=False)
                sys.exit(1)
            print("下一步：" + sys.argv[0] + " land --session <本会话id>")
            return
        time.sleep(60)
    sys.exit(f"{CI_TIMEOUT_S // 60} 分钟未终态，手动 gh run view {run_id} 核查")


def cmd_land(args):
    version = current_version()
    import os

    # 6. 落地核实：release body 与 CHANGELOG section 一致（不信通知层）。
    body = run(["gh", "release", "view", f"v{version}", "--json", "body", "--jq", ".body"]).stdout
    notes = subprocess.run(
        [str(ROOT / "scripts" / "extract-release-notes.sh"), f"v{version}", "/dev/stdout"],
        cwd=ROOT, env={"PATH": RICH_PATH, **os.environ},
        text=True, capture_output=True,
    )
    section = notes.stdout if notes.returncode == 0 else ""
    if section.strip() and section.strip() not in body:
        print("!! GitHub Release body 与 CHANGELOG section 不一致（release.yml 抽取失败？）",
              file=sys.stderr)
        sys.exit(1)

    # 在途班蒸发守卫：窗口内有 active 班且未显式同意 → 拒绝。
    roster = run(["yomi", "cron", "list"]).stdout
    soon = []
    for line in roster.splitlines():
        if " active " not in f" {line} ":
            continue
        m = re.search(r"(\d{4}-\d{2}-\d{2}) (\d{2}):(\d{2})", line)
        if not m:
            continue
        at = datetime.strptime(f"{m.group(1)} {m.group(2)}:{m.group(3)}", "%Y-%m-%d %H:%M")
        if timedelta(0) <= at - datetime.now() <= timedelta(minutes=EVAPORATION_WINDOW_MIN):
            soon.append(line)
    if soon and not args.allow_evaporation:
        print("!! 以下 cron 班将在重启蒸发窗口内到点，拒绝落地：", file=sys.stderr)
        print("\n".join(soon), file=sys.stderr)
        sys.exit(2)

    print(run(["yomi", "rpc", "list_running_sessions"]).stdout)
    print("确认除本会话无在跑任务后按回车继续（Ctrl-C 中止）")
    if not args.yes:
        input()

    run(["brew", "update"], capture=False)
    run(["brew", "upgrade", "yomi"], capture=False)
    link = Path("/opt/homebrew/bin/yomi")
    if not link.is_symlink():
        link.unlink(missing_ok=True)
        run(["brew", "link", "--overwrite", "yomi"], capture=False)
    # 版本核实必须用 homebrew 的 CLI：PATH 里 /Users/hrli/.yomi/bin 与
    # GUI app 的 yomi shim 都排在前面，`yomi` 会解析到 app 内嵌二进制
    # （版本跟 cask 走，不跟 formula 走），误报"升级失败"。
    brew_yomi = "/opt/homebrew/bin/yomi"
    ver = run([brew_yomi, "--version"]).stdout.strip()
    print(f"brew yomi --version = {ver}")
    if version not in ver:
        sys.exit(f"CLI 版本不是 v{version}")

    # 预排自检 cron（必须先排，再动 daemon；名字带版本号保证幂等）。
    if args.session:
        sched = (datetime.now() + timedelta(minutes=2)).strftime("%-M %-H %-d %-m *")
        run(["yomi", "cron", "create", "--name", f"restart-self-check-v{version}",
             "--session", args.session, "--max-runs", "1", "--schedule", sched,
             "--message", "自检重启：yomi doctor + yomi --version，简报结果"])
    else:
        print("--session 未给，跳过自检 cron 预排（skill 要求必排，确认你知道后果）")

    cask = run(["brew", "info", "--cask", "yomi-app"], check=False).stdout
    head1 = cask.splitlines()[0] if cask else ""
    if version in head1:
        print("cask 有新版本，退升开（退出 GUI → 升 cask → 重开）")
        script = (
            'osascript -e \'quit app "Yomi"\' 2>/dev/null; sleep 4; '
            "pgrep -f yomi-gui >/dev/null && kill $(pgrep -f yomi-gui) 2>/dev/null; sleep 2; "
            "brew upgrade --cask yomi-app >>/tmp/yomi-cask-upgrade.log 2>&1; sleep 3; open -a Yomi"
        )
        subprocess.Popen(
            ["sh", "-c", f"sleep 5; {script}"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            start_new_session=True, env={**os.environ, "PATH": RICH_PATH},
        )
        print("退升开脚本已脱离本进程执行（本 daemon 会被杀掉，后半段由 nohup 完成）")
        return

    print("cask 无新版本，常态自杀式 daemon restart")
    subprocess.Popen(
        ["sh", "-c", "sleep 8; yomi daemon restart"],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        start_new_session=True, env={**os.environ, "PATH": RICH_PATH},
    )
    print("restart 已调度（8 秒后执行，本 shell 立即退出——严禁同命令内 sleep+验证）")


def main():
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("check")
    b = sub.add_parser("bump")
    b.add_argument("--level", choices=["patch", "minor", "major"], required=True)
    p = sub.add_parser("publish")
    p.add_argument("--skip-ci", action="store_true")
    sub.add_parser("wait-ci")
    l = sub.add_parser("land")
    l.add_argument("--session", help="本会话 id，用于预排自检 cron")
    l.add_argument("--allow-evaporation", action="store_true",
                   help="接受蒸发窗口内在途 cron 班")
    l.add_argument("--yes", action="store_true", help="跳过在跑会话确认回车")
    args = parser.parse_args()
    globals()[f"cmd_{args.command.replace('-', '_')}"](args)


if __name__ == "__main__":
    main()

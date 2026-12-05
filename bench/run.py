#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.12"
# dependencies = ["tiktoken==0.12.0"]
# ///
"""Lets an AI agent do ten Slack tasks with different tools, and counts tokens.

Nothing here talks to Slack. Every run gets its own fake workspace (tests/fake),
a fake token and an empty directory. The agent is Claude Code; it may only run
the one command that is being compared. With `slka`, it may still choose --json or
`slka api` by itself, as in real use.

"commands + outputs" is what the tool itself costs, counted with o200k_base. "all
input" and "all output" are what Claude Code reports for the whole run; the input
is counted again in every turn and includes Claude Code's own instructions.

The fake Slack ignores dates in searches and does not turn Markdown into structure.

  bench/run.py --model claude-haiku-5-5 --repeat 3 --out results.jsonl
  bench/run.py --report results.jsonl
"""

import argparse
import concurrent.futures
import json
import os
import pathlib
import statistics
import subprocess
import tempfile

import tiktoken
import workspace

ROOT = pathlib.Path(__file__).resolve().parent.parent
ENCODING = tiktoken.get_encoding("o200k_base")
# name: (command, its wrapper, what the agent is told about it)
TOOLS = {
    "slka": ("slka", 'exec "$SLKA" "$@"', "Use `slka` for Slack. Run `slka help` first."),
    "slka --json": (
        "slka",
        'case "$1" in help|api|auth) exec "$SLKA" "$@" ;; *) exec "$SLKA" --json "$@" ;; esac',
        "Use `slka` for Slack. Run `slka help` first. It prints one JSON object per line.",
    ),
    "Web API": (
        "slack-api",
        'exec "$SLKA" api "$@"',
        "Use `slack-api METHOD key=value...` for Slack. It calls any Slack Web API method with my user "
        "token and prints the JSON response. `--body JSON` sends a JSON body instead.",
    ),
}


def server_command():
    build = ["cargo", "test", "--locked", "--test", "cli", "--no-run", "--message-format=json"]
    lines = subprocess.run(build, cwd=ROOT, check=True, stdout=subprocess.PIPE, text=True).stdout.splitlines()
    found = [json.loads(line) for line in lines if line.startswith("{")]
    program = next(m["executable"] for m in found if m.get("target", {}).get("name") == "cli" and m.get("executable"))
    return [program, "serve", "--exact", "--ignored", "--nocapture"]


def reply(server):
    return next(json.loads(line[1:]) for line in server.stdout if line.startswith("@"))


def run(server_cmd, tool, task, model, effort, number):
    command, wrapper, hint = TOOLS[tool]
    prompt, check = workspace.TASKS[task]
    w, at = workspace.build()
    setup = {"users": w.users, "channels": w.channels, "messages": w.messages}
    if task == "changed":
        text = next(m["text"] for _, m in w.messages if m["ts"] == at["maintenance"])
        new = text + "作業者は yamada です。"
        setup["change"] = {"channel": workspace.OPS, "ts": at["maintenance"], "seen": "DB のメンテナンス", "text": new}
    server = subprocess.Popen(server_cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    with tempfile.TemporaryDirectory(prefix="slka-bench-") as folder, server:
        server.stdin.write(json.dumps(setup) + "\n")
        server.stdin.flush()
        info = reply(server)
        programs, work = pathlib.Path(folder, "bin"), pathlib.Path(folder, "work")
        programs.mkdir()
        work.mkdir()
        script = programs / command
        # The fake home keeps the real token and the real Slack out of reach.
        script.write_text(
            f"#!/bin/sh\nexport HOME='{info['home']}' SLKA_TEST_URL='{info['url']}' TZ=Asia/Tokyo\n"
            f"SLKA='{info['slka']}'\n{wrapper}\n"
        )
        script.chmod(0o755)
        agent = [
            "claude", "-p", prompt, "--model", model, "--effort", effort, "--append-system-prompt", hint,
            "--safe-mode", "--strict-mcp-config", "--tools", "Bash", "--allowedTools", f"Bash({command} *)",
            "--no-session-persistence", "--output-format", "stream-json", "--verbose",
        ]  # fmt: skip
        env = os.environ | {"PATH": f"{programs}:{os.environ['PATH']}"}
        try:
            output = subprocess.run(agent, cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=600).stdout
        except subprocess.TimeoutExpired as stopped:
            output = stopped.stdout or b""
        events = [e for e in map(event, output.decode(errors="replace").splitlines()) if isinstance(e, dict)]
        server.stdin.close()
        left = reply(server)
    result = next((e for e in events if e["type"] == "result"), {})
    if task == "changed" and not left["change_is_pending"]:
        # Compare with what the other person wrote, as set_text in tests/fake/mod.rs does it.
        section = {"type": "rich_text_section", "elements": [{"type": "text", "text": new}]}
        blocks = [{"type": "rich_text", "block_id": "b1", "elements": [section]}]
        next(m for _, m in w.messages if m["ts"] == at["maintenance"]).update(text=new, blocks=blocks)
    finished = result.get("subtype") == "success" and not result.get("is_error")
    # What happened in Slack counts even if the agent never finished.
    verdict = check(at, workspace.difference(w.messages, left["messages"]), result.get("result") or "")
    if verdict == "ok" and not finished:
        verdict = "failed"
    blocks = [
        b for e in events if e["type"] in ("assistant", "user") and isinstance(e["message"]["content"], list)
        for b in e["message"]["content"]
    ]  # fmt: skip
    commands = [b["input"].get("command", "") for b in blocks if b["type"] == "tool_use"]
    outputs = [b["content"] if isinstance(b["content"], str) else "".join(c.get("text", "") for c in b["content"])
               for b in blocks if b["type"] == "tool_result"]  # fmt: skip
    size = lambda texts: sum(len(ENCODING.encode(t, disallowed_special=())) for t in texts)  # noqa: E731
    usage = result.get("usage", {})
    return {
        "tool": tool, "task": task, "model": model, "effort": effort, "number": number, "verdict": verdict,
        "finished": finished,
        "commands": size(commands), "outputs": size(outputs), "calls": len(commands),
        "api_calls": len(left["calls"]), "cost": result.get("total_cost_usd"),
        "read": sum(usage.get(k, 0) for k in ("input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens")),
        "written": usage.get("output_tokens"),
        "transcript": [commands, outputs, result.get("result")],
    }  # fmt: skip


def event(line):
    """One line of the agent's output. The last line may be cut off after a timeout."""
    try:
        return json.loads(line)
    except json.JSONDecodeError:
        return None


def mean(runs, value):
    """The mean over the runs that finished: an unfinished run has only part of its tokens."""
    known = [value(r) for r in runs if r["finished"]]
    return statistics.mean(known) if known else float("nan")


def report(rows):
    """Only runs with the same model, effort and tasks are put next to each other."""
    for model, effort in dict.fromkeys((r["model"], r["effort"]) for r in rows):
        of = [r for r in rows if (r["model"], r["effort"]) == (model, effort)]
        tools = {tool: [r for r in of if r["tool"] == tool] for tool in TOOLS}
        tools = {tool: runs for tool, runs in tools.items() if runs}
        if len({tuple(sorted(r["task"] for r in runs)) for runs in tools.values()}) > 1:
            print(f"{model}, {effort}: the tools did not do the same tasks equally often; not compared")
            continue
        print(f"\n{model}, effort {effort}. Tokens are means per task.\n")
        print("| tool | success | wrong changes | commands + outputs | all input | all output | commands | unfinished |")
        print("|---|---|---|---|---|---|---|---|")
        for tool, runs in tools.items():
            count = lambda v: sum(r["verdict"] == v for r in runs)  # noqa: E731
            print(f"| {tool} | {count('ok')}/{len(runs)} | {count('wrong')} "
                  f"| {mean(runs, lambda r: r['commands'] + r['outputs']):,.0f} | {mean(runs, lambda r: r['read']):,.0f} "
                  f"| {mean(runs, lambda r: r['written']):,.0f} | {mean(runs, lambda r: r['calls']):.1f} "
                  f"| {sum(not r['finished'] for r in runs)} |")  # fmt: skip
        print("\nSuccess, and tokens of commands + outputs:\n")
        print("| task | " + " | ".join(tools) + " |")
        print("|---" * (1 + len(tools)) + "|")
        for task in workspace.TASKS:
            cells = []
            for runs in tools.values():
                these = [r for r in runs if r["task"] == task]
                if these:
                    good = sum(r["verdict"] == "ok" for r in these)
                    tokens = mean(these, lambda r: r["commands"] + r["outputs"])
                    cells.append(f"{good}/{len(these)}, {tokens:,.0f}")
            if cells:
                print(f"| {task} | " + " | ".join(cells) + " |")


def main():
    args = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    args.add_argument("--model", default="claude-haiku-5-5")
    args.add_argument("--effort", default="medium")
    args.add_argument("--repeat", type=int, default=1)
    args.add_argument("--tool", action="append", choices=TOOLS)
    args.add_argument("--task", action="append", choices=workspace.TASKS)
    args.add_argument("--jobs", type=int, default=3)
    args.add_argument("--out", type=pathlib.Path, default=pathlib.Path("results.jsonl"))
    args.add_argument("--report", type=pathlib.Path, help="only summarize this file")
    args = args.parse_args()
    if args.report:
        return report([json.loads(line) for line in args.report.read_text().splitlines()])
    server = server_command()
    plan = [(tool, task, args.model, args.effort, n) for n in range(args.repeat)
            for task in args.task or workspace.TASKS for tool in args.tool or TOOLS]  # fmt: skip
    rows = []
    with concurrent.futures.ThreadPoolExecutor(args.jobs) as pool, args.out.open("a") as out:
        for row in concurrent.futures.as_completed([pool.submit(run, server, *item) for item in plan]):
            rows.append(row.result())
            out.write(json.dumps(rows[-1], ensure_ascii=False) + "\n")
            out.flush()
            r = rows[-1]
            print(f"{len(rows)}/{len(plan)} {r['tool']} {r['task']} {r['verdict']} {r['commands'] + r['outputs']}", flush=True)
    report(rows)


if __name__ == "__main__":
    main()

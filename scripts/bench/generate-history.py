#!/usr/bin/env python3
"""Generates a synthetic, privacy-free provider history for collector benchmarks.

The layout mirrors what ArcMeter discovers under a home directory:
  .claude/projects/<project>/<session>.jsonl
  .codex/sessions/<yyyy>/<mm>/<dd>/rollout-<id>.jsonl
  .grok/sessions/<project>/<session>/updates.jsonl
  .gemini/tmp/<hash>/chats/session-<id>.json

Most sessions are "archived" (old mtimes); a handful are recent and get appended to
by the benchmark. Content is filler text, never real prompts.

usage: generate-history.py <home-dir> [--scale 1.0] [--seed 7]
"""
import argparse
import json
import os
import random
import time

DAY = 86_400


def filler(rng, size):
    words = ("lorem", "ipsum", "dolor", "sit", "amet", "arc", "meter", "token", "cache", "build")
    out, total = [], 0
    while total < size:
        word = rng.choice(words)
        out.append(word)
        total += len(word) + 1
    return " ".join(out)


def set_age(path, rng, archived):
    now = time.time()
    age = rng.uniform(3 * DAY, 400 * DAY) if archived else rng.uniform(0, 3_600)
    os.utime(path, (now - age, now - age))


def target_size(rng, mean):
    return max(4_000, int(rng.lognormvariate(0, 0.9) * mean * 0.67))


def claude_session(path, rng, session, project, size):
    with open(path, "w") as handle:
        written, turn = 0, 0
        while written < size:
            turn += 1
            ts = f"2026-{rng.randint(1, 11):02d}-{rng.randint(1, 28):02d}T{rng.randint(0, 23):02d}:{rng.randint(0, 59):02d}:{rng.randint(0, 59):02d}Z"
            user = {"type": "user", "sessionId": session, "timestamp": ts, "cwd": f"/work/{project}",
                    "uuid": f"u-{session}-{turn}", "message": {"role": "user", "content": filler(rng, rng.randint(200, 3_000))}}
            assistant = {"type": "assistant", "sessionId": session, "timestamp": ts, "cwd": f"/work/{project}",
                         "requestId": f"req-{session}-{turn}", "uuid": f"a-{session}-{turn}",
                         "message": {"id": f"msg-{session}-{turn}", "model": "claude-sonnet-5-20260801",
                                     "content": [{"type": "text", "text": filler(rng, rng.randint(300, 4_000))}],
                                     "usage": {"input_tokens": rng.randint(1, 4_000), "cache_read_input_tokens": rng.randint(0, 90_000),
                                               "cache_creation_input_tokens": rng.randint(0, 8_000), "output_tokens": rng.randint(1, 3_000)}}}
            for record in (user, assistant):
                line = json.dumps(record) + "\n"
                handle.write(line)
                written += len(line)


def codex_session(path, rng, session, size):
    with open(path, "w") as handle:
        ordinal = 0

        def emit(record):
            nonlocal ordinal
            record["ordinal"] = ordinal
            ordinal += 1
            line = json.dumps(record) + "\n"
            handle.write(line)
            return len(line)

        written = emit({"timestamp": "2026-08-27T12:00:00Z", "type": "session_meta", "payload": {"id": session, "cwd": "/work/codex"}})
        turn = 0
        while written < size:
            turn += 1
            written += emit({"timestamp": "2026-08-27T12:00:01Z", "type": "turn_context", "payload": {"turn_id": f"t{turn}", "model": "gpt-5.6-sol"}})
            written += emit({"timestamp": "2026-08-27T12:00:02Z", "type": "response_item", "payload": {"type": "message", "text": filler(rng, rng.randint(500, 5_000))}})
            written += emit({"timestamp": "2026-08-27T12:00:03Z", "type": "event_msg", "payload": {"type": "token_count", "info": {"last_token_usage": {
                "input_tokens": rng.randint(100, 50_000), "cached_input_tokens": rng.randint(0, 40_000), "output_tokens": rng.randint(10, 4_000),
                "reasoning_output_tokens": rng.randint(0, 1_000), "total_tokens": rng.randint(200, 60_000)}}}})


def grok_session(path, rng, session, size):
    with open(path, "w") as handle:
        written, turn = 0, 0
        while written < size:
            turn += 1
            chunk = {"timestamp": "2026-08-20T12:00:00Z", "method": "session/update", "params": {"sessionId": session, "update": {
                "sessionUpdate": "agent_message_chunk", "content": {"text": filler(rng, rng.randint(200, 2_000))}}}}
            done = {"timestamp": f"2026-08-20T12:{turn % 60:02d}:00Z", "method": "session/update", "params": {"sessionId": session, "update": {
                "sessionUpdate": "turn_completed", "prompt_id": f"turn-{turn}", "usage": {"inputTokens": rng.randint(10, 9_000),
                "outputTokens": rng.randint(1, 900), "totalTokens": rng.randint(20, 9_900), "modelUsage": {"grok-build-1": {
                    "inputTokens": rng.randint(10, 9_000), "outputTokens": rng.randint(1, 900), "totalTokens": rng.randint(20, 9_900)}}}}}}
            for record in (chunk, done):
                line = json.dumps(record) + "\n"
                handle.write(line)
                written += len(line)


def gemini_session(path, rng, session, size):
    messages, written = [], 0
    while written < size:
        text = filler(rng, rng.randint(300, 3_000))
        messages.append({"sessionId": session, "timestamp": "2026-08-20T12:00:00Z", "model": "gemini-3-pro",
                         "content": text, "usageMetadata": {"promptTokenCount": rng.randint(10, 9_000),
                                                            "candidatesTokenCount": rng.randint(1, 900), "totalTokenCount": rng.randint(20, 9_900)}})
        written += len(text) + 200
    with open(path, "w") as handle:
        json.dump({"sessionId": session, "messages": messages}, handle)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("home")
    parser.add_argument("--scale", type=float, default=1.0)
    parser.add_argument("--seed", type=int, default=7)
    args = parser.parse_args()
    rng = random.Random(args.seed)
    home = os.path.abspath(args.home)
    counts = {key: max(1, int(value * args.scale)) for key, value in
              {"claude": 2_000, "codex": 1_000, "grok": 200, "gemini": 100}.items()}
    active = []

    for index in range(counts["claude"]):
        project = f"-work-project-{index % 40}"
        directory = os.path.join(home, ".claude", "projects", project)
        os.makedirs(directory, exist_ok=True)
        path = os.path.join(directory, f"session-{index:05d}.jsonl")
        claude_session(path, rng, f"claude-{index}", project, target_size(rng, 100_000))
        archived = index >= 10
        set_age(path, rng, archived)
        if not archived:
            active.append(("claude", path))
    for index in range(counts["codex"]):
        directory = os.path.join(home, ".codex", "sessions", "2026", f"{index % 12 + 1:02d}", f"{index % 28 + 1:02d}")
        os.makedirs(directory, exist_ok=True)
        path = os.path.join(directory, f"rollout-{index:05d}.jsonl")
        codex_session(path, rng, f"codex-{index}", target_size(rng, 80_000))
        archived = index >= 5
        set_age(path, rng, archived)
        if not archived:
            active.append(("codex", path))
    for index in range(counts["grok"]):
        directory = os.path.join(home, ".grok", "sessions", f"project-{index % 10}", f"grok-{index}")
        os.makedirs(directory, exist_ok=True)
        path = os.path.join(directory, "updates.jsonl")
        grok_session(path, rng, f"grok-{index}", target_size(rng, 50_000))
        set_age(path, rng, True)
    for index in range(counts["gemini"]):
        directory = os.path.join(home, ".gemini", "tmp", f"{index % 20:04x}", "chats")
        os.makedirs(directory, exist_ok=True)
        path = os.path.join(directory, f"session-{index:05d}.json")
        gemini_session(path, rng, f"gemini-{index}", target_size(rng, 30_000))
        set_age(path, rng, True)

    with open(os.path.join(home, "active-sessions.txt"), "w") as handle:
        for provider, path in active:
            handle.write(f"{provider}\t{path}\n")
    total_files = sum(counts.values())
    total_bytes = 0
    for root, _, files in os.walk(home):
        for name in files:
            if name != "active-sessions.txt":
                total_bytes += os.path.getsize(os.path.join(root, name))
    print(json.dumps({"files": total_files, "bytes": total_bytes, "active": len(active)}))


if __name__ == "__main__":
    main()

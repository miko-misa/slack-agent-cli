#!/usr/bin/env python3
"""Check Slack behaviour that docs/DESIGN.md section 13 depends on (T1-T9).

Uses only the standard library and synthetic text, and writes only to a private
channel it creates. The token is read from a hidden prompt and never printed.

  verify_slack.py link      print the pre-filled "create app" link
  verify_slack.py auth      paste a token, verify it, store it (0600)
  verify_slack.py auto      T3-T7 and T9 (no manual steps)
  verify_slack.py edge      markdown_text corner cases, long text, search hits in threads
  verify_slack.py manual    T2 and T8 (after typing two messages by hand)
  verify_slack.py compare   search vs history, structure of edits, thread windows
  verify_slack.py files     T11: upload a synthetic PNG, then see how its download URL answers
  verify_slack.py cleanup   delete the uploaded file and archive the test channel
"""
import getpass
import hashlib
import json
import os
import re
import sys
import struct
import time
import urllib.error
import urllib.parse
import urllib.request
import zlib

HOME = os.path.expanduser("~")
CONFIG = os.path.join(os.environ.get("XDG_CONFIG_HOME") or os.path.join(HOME, ".config"), "slka")
TOKENS = os.path.join(CONFIG, "tokens")
STATE = os.path.join(CONFIG, "verify.json")
ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SECRET = re.compile(r"(xox[a-z][-.]|xapp-)[0-9A-Za-z.%-]{6,}")


def mask(text):
    return SECRET.sub("[masked]", str(text))


def die(message):
    sys.exit("err " + mask(message))


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


OPENER = urllib.request.build_opener(NoRedirect)


def api(token, method, _headers=None, **params):
    """Call one Slack method. Returns the JSON body, including ok=false bodies."""
    data = {k: v if isinstance(v, str) else json.dumps(v, ensure_ascii=False) for k, v in params.items()}
    request = urllib.request.Request(
        "https://slack.com/api/" + method,
        data=urllib.parse.urlencode(data).encode(),
        headers={"Authorization": "Bearer " + token, "User-Agent": "slka-verify"},
    )
    for _ in range(4):
        try:
            with OPENER.open(request, timeout=30) as response:
                if _headers is not None:
                    _headers.update({k.lower(): v for k, v in response.headers.items()})
                return json.loads(response.read())
        except urllib.error.HTTPError as error:
            if error.code != 429:
                die("%s: HTTP %d" % (method, error.code))
            time.sleep(int(error.headers.get("Retry-After") or 5) + 1)
        except (urllib.error.URLError, OSError, ValueError) as error:
            die("%s: %s" % (method, type(error).__name__))
    die(method + ": still rate limited")


def must(token, method, **params):
    body = api(token, method, **params)
    if not body.get("ok"):
        die("%s: %s needed=%s" % (method, body.get("error"), body.get("needed")))
    return body


def write_private(path, text):
    os.makedirs(CONFIG, mode=0o700, exist_ok=True)
    os.chmod(CONFIG, 0o700)
    temporary = "%s.%d" % (path, os.getpid())
    fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "w") as handle:
        handle.write(text)
    os.replace(temporary, path)


def load():
    try:
        with open(TOKENS) as handle:
            team, _domain, user, token = handle.readline().rstrip("\n").split("\t")
    except (OSError, ValueError):
        die("no token yet. Run: scripts/verify_slack.py auth")
    return team, user, token


def load_state():
    try:
        with open(STATE) as handle:
            return json.load(handle)
    except (OSError, ValueError):
        return {}


# ---------------------------------------------------------------- commands


def manifest():
    """Read the few YAML shapes used by slack-app-manifest.yaml (no dependency)."""
    root, stack = {}, []
    stack.append((-1, root))
    last = None
    with open(os.path.join(ROOT, "slack-app-manifest.yaml")) as handle:
        for line in handle:
            if not line.strip() or line.lstrip().startswith("#"):
                continue
            indent, text = len(line) - len(line.lstrip()), line.strip()
            if text.startswith("- "):
                parent, key = last
                if not isinstance(parent[key], list):
                    parent[key] = []
                parent[key].append(text[2:])
                continue
            while stack[-1][0] >= indent:
                stack.pop()
            key, _, value = text.partition(":")
            value = value.strip()
            container = stack[-1][1]
            container[key] = {"true": True, "false": False}.get(value, value) if value else {}
            if not value:
                stack.append((indent, container[key]))
                last = (container, key)
    return root


def cmd_link():
    body = json.dumps(manifest(), separators=(",", ":"))
    print("https://api.slack.com/apps?new_app=1&manifest_json=" + urllib.parse.quote(body, safe=""))


def cmd_auth():
    if len(sys.argv) > 2:
        die("do not pass the token as an argument; it would stay in your shell history")
    if sys.stdin.isatty():
        token = getpass.getpass("Paste the User OAuth Token (hidden), then Enter: ").strip()
    else:
        token = sys.stdin.readline().strip()
    if not re.match(r"^xoxp-[0-9A-Za-z-]{10,}$", token):
        kind = next((p for p in ("xoxe.", "xoxb-", "xoxc-", "xoxd-", "xapp-") if token.startswith(p)), None)
        die("expected a token starting with xoxp-" + (", got a %s... token" % kind if kind else ""))
    headers = {}
    who = api(token, "auth.test", _headers=headers)
    if not who.get("ok"):
        die("auth.test: %s" % who.get("error"))
    domain = urllib.parse.urlparse(who["url"]).hostname.split(".")[0]
    write_private(TOKENS, "\t".join((who["team_id"], domain, who["user_id"], token)) + "\n")
    granted = set(filter(None, re.split(r"[,\s]+", headers.get("x-oauth-scopes", ""))))
    missing = [s for s in manifest()["oauth_config"]["scopes"]["user"] if s not in granted]
    print("ok: %s @ %s" % (who["user"], who["team"]))
    print("missing scopes: " + (", ".join(missing) if missing else "none"))


def channel(token):
    state = load_state()
    if state.get("channel"):
        return state["channel"], state["name"]
    name = "slka-test-" + time.strftime("%m%d%H%M%S")
    made = must(token, "conversations.create", name=name, is_private="true")["channel"]
    write_private(STATE, json.dumps({"channel": made["id"], "name": made["name"]}))
    return made["id"], made["name"]


def post(token, chan, **params):
    body = api(token, "chat.postMessage", channel=chan, **params)
    time.sleep(1.1)
    return body


def fetch(token, chan, ts):
    found = must(token, "conversations.history", channel=chan, latest=ts, oldest=ts, inclusive="true", limit="1")
    return found["messages"][0] if found["messages"] else None


def leaves(node, path=""):
    """Flatten blocks to (path, element) for everything that is not a container."""
    if isinstance(node, list):
        for index, item in enumerate(node):
            yield from leaves(item, "%s/%d" % (path, index))
    elif isinstance(node, dict):
        if isinstance(node.get("elements"), list):
            yield from leaves(node["elements"], path + "/" + node.get("type", "?"))
        else:
            yield path, node


def without_block_ids(node):
    if isinstance(node, list):
        return [without_block_ids(item) for item in node]
    if isinstance(node, dict):
        return {k: without_block_ids(v) for k, v in node.items() if k != "block_id"}
    return node


def file_ids(message):
    return [f["id"] for f in message.get("files") or []]


def brief(message):
    out = []
    for path, leaf in leaves(message.get("blocks") or []):
        body = leaf.get("text") or leaf.get("name") or leaf.get("user_id") or leaf.get("channel_id") or leaf.get("url") or leaf.get("range")
        if isinstance(body, dict):
            body = body.get("text")
        style = "+".join(leaf.get("style") or {}) if isinstance(leaf.get("style"), dict) else ""
        where = [p for p in path.split("/") if p in ("rich_text_list", "rich_text_preformatted", "rich_text_quote")]
        out.append("%s%s%s%r" % (where[0][10:] + ":" if where else "", leaf.get("type"), "(%s)" % style if style else "", body))
    return " | ".join(out) or "(no blocks)"


def show(label, value):
    print("  %-28s %s" % (label, mask(value)))


def cmd_auto():
    _team, user, token = load()
    chan, name = channel(token)
    print("channel: %s" % name)
    nonce = "q%x" % int(time.time())

    cases = {
        "bold spaced": ("前 **太字** 後", "前 *太字* 後"),
        "bold next to Japanese": ("前**太字**後", "前*太字*後"),
        "bold with brackets": ("これは**「太字」**です", "これは*「太字」*です"),
        "mention": ("<@%s> さん" % user, "<@%s> さん" % user),
        "channel link": ("<#%s> です" % chan, "<#%s> です" % chan),
        "single newline": ("一行目\n二行目", "一行目\n二行目"),
        "emoji": ("完了 :tada:", "完了 :tada:"),
        "list": ("- 一つ目\n- 二つ目", "- 一つ目\n- 二つ目"),
        "inline code": ("`a < b && c` です", "`a &lt; b &amp;&amp; c` です"),
        "code block": ("```\nif a < b:\n    x\n```", "```\nif a &lt; b:\n    x\n```"),
        "link": ("[例](https://example.com/)", "<https://example.com/|例>"),
        "symbols": ("a < b & c > d", "a &lt; b &amp; c &gt; d"),
        "strike": ("~~取消~~", "~取消~"),
        "quote": ("> 引用", "> 引用"),
    }
    for title, key, index in (("T3 markdown_text", "markdown_text", 0), ("T4 text (mrkdwn)", "text", 1)):
        print(title)
        for label, pair in cases.items():
            body = post(token, chan, **{key: pair[index]})
            if not body.get("ok"):
                show(label, "ERROR " + str(body.get("error")))
                continue
            got = fetch(token, chan, body["ts"])
            show(label, brief(got))
            show("", "text=%r" % got.get("text"))
            if label == "mention":
                changed = api(token, "chat.update", channel=chan, ts=body["ts"], **{key: pair[index] + " 編集後"})
                after = fetch(token, chan, body["ts"])
                show("  then chat.update", "%s | %s | edited=%s" % (changed.get("error") or "ok", brief(after), "edited" in after))

    print("T5 history with only oldest + limit=2 (posted 1..5)")
    stamps = [post(token, chan, text="番号%d" % i)["ts"] for i in range(1, 6)]
    for label, extra in (("oldest=1", {}), ("oldest=1 latest=5", {"latest": stamps[4]})):
        got = must(token, "conversations.history", channel=chan, oldest=stamps[0], limit="2", **extra)
        show(label, [m["text"] for m in got["messages"]] + ["has_more=%s" % got.get("has_more")])

    print("T6 one reply from conversations.replies")
    parent = post(token, chan, text="親")["ts"]
    replies = [post(token, chan, text="返信%d" % i, thread_ts=parent)["ts"] for i in range(1, 4)]
    second = replies[1]
    for label, extra in (
        ("ts=parent, range=2nd, limit1", {"ts": parent, "oldest": second, "latest": second, "inclusive": "true", "limit": "1"}),
        ("ts=parent, range=2nd", {"ts": parent, "oldest": second, "latest": second, "inclusive": "true"}),
        ("ts=2nd reply", {"ts": second}),
        ("ts=2nd reply, range, limit1", {"ts": second, "oldest": second, "latest": second, "inclusive": "true", "limit": "1"}),
        ("ts=parent, oldest=1st, limit1", {"ts": parent, "oldest": replies[0], "limit": "1"}),
        ("ts=parent, latest=3rd, limit1", {"ts": parent, "latest": replies[2], "limit": "1"}),
    ):
        got = api(token, "conversations.replies", channel=chan, **extra)
        show(label, got.get("error") or [m["text"] for m in got["messages"]])
    show("history at reply ts", (fetch(token, chan, second) or {}).get("text"))

    print("T2 (preview, API-posted) change one rich_text leaf")
    made = post(token, chan, text="明日の 10 時に *会議* です <@%s>\n• 一つ目\n• 二つ目\n`code`" % user)
    substitute(token, chan, fetch(token, chan, made["ts"]), "10 時", "11 時")

    print("T9 same text everywhere, T7 search.messages (indexing can take a while)")
    sentence = "接続プールの上限を見直しました <@%s> & `x<y` %s" % (user, nonce)
    made = post(token, chan, text=sentence.replace("&", "&amp;").replace("x<y", "x&lt;y"))
    ts = made["ts"]
    history = fetch(token, chan, ts)["text"]
    show("post == history", made["message"]["text"] == history)
    show("history text", repr(history))
    hit = None
    for waited in range(0, 181, 15):
        found = api(token, "search.messages", query=nonce, count="5")
        if not found.get("ok"):
            show("search.messages", "ERROR %s needed=%s" % (found.get("error"), found.get("needed")))
            return
        hit = next((m for m in found["messages"]["matches"] if m["ts"] == ts), None)
        if hit:
            show("indexed after about", "%d s" % waited)
            break
        time.sleep(15)
    if not hit:
        show("search.messages", "not indexed within 180 s; run auto again later")
        return
    show("search == history", hit["text"] == history)
    show("search text", repr(hit["text"]))
    show("search fields", sorted(hit))
    for query in ("接続プール", "プール", "上限", "見直し", "接続プールの上限を見直しました", '"プールの上限"', "ルの上"):
        scoped = "%s in:%s" % (query, name)
        found = api(token, "search.messages", query=scoped, count="20")
        matches = found["messages"]["matches"] if found.get("ok") else []
        show(query, "hit=%s others_outside_channel=%d" % (any(m["ts"] == ts for m in matches), sum(m["channel"]["id"] != chan for m in matches)))


def cmd_edge():
    _team, _user, token = load()
    chan, name = channel(token)
    print("channel: %s" % name)
    cases = {
        "underscores": "snake_case_name と a_b_c",
        "asterisks": "3*4*5 と 2 * 3 * 4",
        "heading": "# 見出し\n本文",
        "numbered, nested": "1. 一\n2. 二\n   - 入れ子",
        "blank lines": "段落1\n\n段落2\n\n\n段落3",
        "here": "<!here> 確認",
        "plain @here": "@here @channel 確認",
        "slack-style link": "<https://example.com/|例>",
        "bare url": "https://example.com/a_b_c?x=1&y=2 です",
        "url then Japanese": "https://example.com/aです",
        "entities": "&amp; と &lt;b&gt;",
        "html": "<b>太字</b> と Vec<String>",
        "table": "| a | b |\n|---|---|\n| 1 | 2 |",
        "escapes": "\\*星\\*",
        "tasks": "- [ ] 未\n- [x] 済",
        "hash number": "#123 と #general",
        "leading spaces": "    四つの空白で始まる行",
        "rule": "前\n\n---\n\n後",
    }
    print("markdown_text corner cases")
    for label, text in cases.items():
        body = post(token, chan, markdown_text=text)
        if not body.get("ok"):
            show(label, "ERROR " + str(body.get("error")))
            continue
        got = fetch(token, chan, body["ts"])
        show(label, "%s  types=%s" % (brief(got), [b["type"] for b in got.get("blocks") or []]))
        show("", "text=%r" % got.get("text"))
    print("markdown_text length")
    for size in (3000, 4500, 11900, 12001):
        start = post(token, chan, text="長さ %d" % size)["ts"]
        body = post(token, chan, markdown_text=("あいうえおかきく。\n" * (size // 10 + 1))[:size])
        after = must(token, "conversations.history", channel=chan, oldest=start, limit="20")["messages"]
        show("%d chars" % size, "%s messages=%d text=%s" % (body.get("error") or "ok", len(after), [len(m["text"]) for m in after]))
    print("search hit inside a thread")
    nonce = "r%x" % int(time.time())
    parent = post(token, chan, markdown_text="親")["ts"]
    reply = post(token, chan, markdown_text="返信 " + nonce, thread_ts=parent)["ts"]
    for waited in range(0, 181, 15):
        hit = next((m for m in must(token, "search.messages", query=nonce)["messages"]["matches"] if m["ts"] == reply), None)
        if hit:
            break
        time.sleep(15)
    show("found", bool(hit))
    if hit:
        show("thread_ts in permalink", "thread_ts=" + parent in hit["permalink"])


def substitute(token, chan, message, old, new):
    """Replace one exact match inside one rich_text leaf and compare the rest."""
    blocks = message.get("blocks") or []
    show("before", brief(message))
    if not {b.get("type") for b in blocks} <= {"rich_text", "header", "divider"}:
        show("result", "unsupported blocks: %s" % [b.get("type") for b in blocks])
        return
    edited = json.loads(json.dumps(blocks))
    hits = [leaf for _p, leaf in leaves(edited) if leaf.get("type") == "text" and old in leaf["text"]]
    if len(hits) != 1 or hits[0]["text"].count(old) != 1:
        show("result", "%r found in %d leaves" % (old, len(hits)))
        return
    hits[0]["text"] = hits[0]["text"].replace(old, new)
    body = api(token, "chat.update", channel=chan, ts=message["ts"], blocks=edited, text=message["text"].replace(old, new))
    show("chat.update", body.get("error") or "ok")
    if not body.get("ok"):
        return
    after = fetch(token, chan, message["ts"])
    show("after", brief(after))
    show("whole structure as sent", without_block_ids(after.get("blocks")) == without_block_ids(edited))
    show("same file IDs", file_ids(message) == file_ids(after))
    show("edited flag", "edited" in after)


def cmd_compare():
    """Read paths and edits that need messages already in the test channel."""
    _team, user, token = load()
    chan, name = channel(token)
    page = must(token, "conversations.history", channel=chan, limit="100")["messages"]
    history = {m["ts"]: m for m in page}
    found = {}
    for number in ("1", "2"):
        for m in must(token, "search.messages", query="in:" + name, count="100", page=number, sort="timestamp")["messages"]["matches"]:
            if m["channel"]["id"] == chan:
                found[m["ts"]] = m
    both = [t for t in found if t in history]
    same = lambda key: sum(key(history[t]) == key(found[t]) for t in both)
    print("T9 the same message from search.messages and conversations.history")
    show("messages in both", len(both))
    show("blocks equal", same(lambda m: without_block_ids(m.get("blocks"))))
    show("text equal", same(lambda m: m.get("text")))
    show("file IDs equal", same(file_ids))
    show("messages with files", sum(bool(file_ids(history[t])) for t in both))

    print("T9 write responses and conversations.history")
    for label, text in (("plain", "確認 10 時"), ("rich", "# 見出し\n**太字** <@%s> https://example.com/ :tada:\n- 一つ目\n- `code`\n\n| a | b |\n|---|---|\n| 1 | 2 |" % user)):
        made = post(token, chan, markdown_text=text)
        now = fetch(token, chan, made["ts"])
        show(label + ": postMessage blocks", without_block_ids(made["message"].get("blocks")) == without_block_ids(now.get("blocks")))
        body = api(token, "chat.update", channel=chan, ts=made["ts"], markdown_text=text + "\n\n追記")
        now = fetch(token, chan, made["ts"])
        answer = body.get("message") or {}
        show(label + ": update blocks", "%s (in response: %s)" % (without_block_ids(answer.get("blocks")) == without_block_ids(now.get("blocks")), "blocks" in answer))
        time.sleep(8)
        later = fetch(token, chan, made["ts"])
        show(label + ": unchanged after 8 s", without_block_ids(later.get("blocks")) == without_block_ids(now.get("blocks")))

    print("T9 attachments can change while blocks stay the same")
    card = lambda text: [{"title": "題名", "text": text, "fallback": text}]
    made = post(token, chan, text="添付つき", attachments=card("承認前"))
    old = fetch(token, chan, made["ts"])
    api(token, "chat.update", channel=chan, ts=made["ts"], text="添付つき", attachments=card("承認済み"))
    new = fetch(token, chan, made["ts"])
    show("blocks equal", without_block_ids(old.get("blocks")) == without_block_ids(new.get("blocks")))
    show("attachments equal", old.get("attachments") == new.get("attachments"))
    link = must(token, "chat.getPermalink", channel=chan, message_ts=made["ts"])["permalink"]
    shared = post(token, chan, markdown_text="共有 " + link)
    time.sleep(6)
    preview = (fetch(token, chan, shared["ts"]) or {}).get("attachments") or []
    show("preview has from_url", [("from_url" in a) for a in preview])

    print("T2c markdown_text replaces a hand-typed message that has a file")
    target = next((m for m in page if m.get("user") == user and not m.get("app_id") and m.get("files")), None)
    if target:
        body = api(token, "chat.update", channel=chan, ts=target["ts"], markdown_text="全文を **置き換え** ました")
        after = fetch(token, chan, target["ts"])
        show("chat.update", body.get("error") or "ok")
        show("after", brief(after))
        show("same file IDs", file_ids(target) == file_ids(after))
    print("T2d change one leaf: nested list, heading and divider")
    made = post(token, chan, markdown_text="1. 一つ目 **太字**\n2. 二つ目\n   - 10 時に <@%s>\n\n> 引用\n\n`code`" % user)
    substitute(token, chan, fetch(token, chan, made["ts"]), "10 時", "11 時")
    made = post(token, chan, markdown_text="# 見出し\n10 時に集合\n\n---\n\n後の段落 **太字**")
    substitute(token, chan, fetch(token, chan, made["ts"]), "10 時", "11 時")

    print("T6 reading a thread")
    lone = post(token, chan, text="返信のない投稿")["ts"]
    show("ts=message without replies", [m["text"] for m in must(token, "conversations.replies", channel=chan, ts=lone, limit="1")["messages"]])
    parent = post(token, chan, text="親")["ts"]
    replies = [post(token, chan, text="返信%d" % i, thread_ts=parent)["ts"] for i in range(1, 6)]
    for label, extra in (("first 2", {"limit": "2"}), ("from the 3rd reply, 2", {"oldest": replies[2], "inclusive": "true", "limit": "2"})):
        got = must(token, "conversations.replies", channel=chan, ts=parent, **extra)
        show(label, [m["text"] for m in got["messages"]] + ["has_more=%s" % got.get("has_more")])

    print("T5 everything in the hour after a message")
    stamps = [post(token, chan, text="後%d" % i)["ts"] for i in range(1, 5)]
    until = "%d.000000" % (int(stamps[0].split(".")[0]) + 3600)
    got = must(token, "conversations.history", channel=chan, oldest=stamps[0], latest=until, limit="100")
    show("oldest=1 latest=+1h", [m["text"] for m in got["messages"]] + ["has_more=%s" % got.get("has_more")])


def cmd_manual():
    _team, user, token = load()
    chan, _name = channel(token)
    messages = must(token, "conversations.history", channel=chan, limit="50")["messages"]
    typed = [m for m in messages if m.get("user") == user and not m.get("app_id") and not m.get("bot_id") and m.get("type") == "message" and m.get("subtype") in (None, "file_share")]
    print("hand-typed messages found: %d" % len(typed))
    target = next((m for m in typed if "10 時" in m.get("text", "")), None)
    print("T2 hand-typed message")
    if target:
        substitute(token, chan, target, "10 時", "11 時")
        print("T2b markdown_text update of the same message")
        body = api(token, "chat.update", channel=chan, ts=target["ts"], markdown_text="全文を **置き換え** ました")
        after = fetch(token, chan, target["ts"])
        show("chat.update", body.get("error") or "ok")
        show("after", brief(after))
        show("same file IDs", file_ids(target) == file_ids(after))
    else:
        show("result", 'no hand-typed message containing "10 時"')
    print("T8 delete a hand-typed message")
    target = next((m for m in typed if "削除" in m.get("text", "")), None)
    if target:
        show("chat.delete", api(token, "chat.delete", channel=chan, ts=target["ts"]).get("error") or "ok")
    else:
        show("result", 'no hand-typed message containing "削除"')


def png(width, height):
    """A small valid PNG with a gradient, made without any library."""
    rows = b""
    for y in range(height):
        rows += b"\x00" + b"".join(bytes((x * 255 // width, y * 255 // height, 128)) for x in range(width))

    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    header = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b"")


def probe(url, token):
    """One GET without following redirects. Shows only status, host and type."""
    headers = {"User-Agent": "slka-verify"}
    if token:
        headers["Authorization"] = "Bearer " + token
    try:
        with OPENER.open(urllib.request.Request(url, headers=headers), timeout=30) as response:
            body = response.read()
            return response.status, response.headers.get("Content-Type"), None, body
    except urllib.error.HTTPError as error:
        where = error.headers.get("Location")
        host = urllib.parse.urlsplit(urllib.parse.urljoin(url, where)).hostname if where else None
        return error.code, error.headers.get("Content-Type"), host, b""


def cmd_files():
    _team, _user, token = load()
    chan, name = channel(token)
    data = png(64, 48)
    upload = must(token, "files.getUploadURLExternal", filename="slka probe 1.png", length=str(len(data)))
    show("upload url host", urllib.parse.urlsplit(upload["upload_url"]).hostname)
    request = urllib.request.Request(upload["upload_url"], data=data, headers={"User-Agent": "slka-verify"})
    with OPENER.open(request, timeout=30) as response:
        show("upload status", response.status)
    must(token, "files.completeUploadExternal", channel_id=chan, files=[{"id": upload["file_id"], "title": "slka probe"}])
    state = load_state()
    state.setdefault("files", []).append(upload["file_id"])
    write_private(STATE, json.dumps(state))
    time.sleep(3)
    info = must(token, "files.info", file=upload["file_id"])["file"]
    print("T11 file %s in %s, sha256 %s, %d bytes" % (upload["file_id"], name, hashlib.sha256(data).hexdigest()[:16], len(data)))
    for key in ("name", "title", "mimetype", "filetype", "mode", "is_external", "file_access", "size"):
        show(key, info.get(key))
    for key in ("url_private", "url_private_download", "permalink"):
        show(key + " host", urllib.parse.urlsplit(info.get(key) or "").hostname)
    for key in ("url_private", "url_private_download"):
        for label, with_token in (("with token", token), ("without token", None)):
            status, kind, redirect, body = probe(info[key], with_token)
            same = body == data
            show("%s %s" % (key, label), "HTTP %s, %s, redirect to %s, %d bytes, same as uploaded: %s"
                 % (status, kind, redirect, len(body), same))


def cmd_cleanup():
    _team, _user, token = load()
    state = load_state()
    if not state.get("channel"):
        die("no test channel recorded")
    for file in state.get("files", []):
        print("delete %s: %s" % (file, api(token, "files.delete", file=file).get("error") or "ok"))
    body = api(token, "conversations.archive", channel=state["channel"])
    print("archive %s: %s" % (state["name"], body.get("error") or "ok"))
    if body.get("ok"):
        os.remove(STATE)


if __name__ == "__main__":
    commands = {"link": cmd_link, "auth": cmd_auth, "auto": cmd_auto, "edge": cmd_edge, "manual": cmd_manual, "compare": cmd_compare, "files": cmd_files, "cleanup": cmd_cleanup}
    if len(sys.argv) < 2 or sys.argv[1] not in commands:
        sys.exit(__doc__)
    try:
        commands[sys.argv[1]]()
    except KeyboardInterrupt:
        sys.exit("\ncancelled")

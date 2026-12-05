"""A synthetic workspace and ten tasks in it. No real person, message or ID is used."""

import re

START = 1_796_400_000  # the same as in tests/fake/mod.rs
ME, TANAKA, HANAKO, ICHIRO, ALEX, YAMADA, ITO = (f"U{n:07}" for n in range(1, 8))
GENERAL, RANDOM, OPS, DESIGN, DEV = (f"C{n:07}" for n in range(1, 6))

PEOPLE = [
    ("sato", "佐藤 健"), ("tanaka", "田中 美咲"), ("suzuki", "鈴木 花子"), ("suzuki", "鈴木 一郎"),
    ("Alex Kim", "Alex Kim"), ("yamada", "山田 太郎"), ("ito", "伊藤 舞"), ("Maria Lopez", "Maria Lopez"),
    ("kobayashi", "小林 蓮"), ("watanabe", "渡辺 葵"), ("Chris Wong", "Chris Wong"), ("nakamura", "中村 翔"),
]  # fmt: skip
FILLER = [
    "了解です。午後に確認します。",
    "Thanks, I will take a look after lunch.",
    "ステージング環境の更新が終わりました。気になる点があれば教えてください。",
    "The build is green again. It was a flaky test in the billing package.",
    "来週の当番表を更新しました。変更したい人は金曜までに連絡してください。",
    "Could somebody review my pull request? It only touches the docs.",
    "月次レポートの下書きを共有フォルダーに置きました。数字はまだ仮です。",
    "ログの保存期間を 30 日から 90 日に延ばす案について、意見を集めています。",
]


def user(n, display, real):
    """Roughly the fields and the size that users.list returns."""
    uid = f"U{n:07}"
    image = f"https://avatars.example.com/2026-01-10/{uid.lower()}_0123456789abcdef0123"
    return {
        "id": uid, "team_id": "T0000001", "name": f"login{n}", "deleted": False, "color": "9f69e7",
        "real_name": real, "tz": "Asia/Tokyo", "tz_label": "Japan Standard Time", "tz_offset": 32400,
        "profile": {
            "title": "", "phone": "", "skype": "", "real_name": real, "real_name_normalized": real,
            "display_name": display, "display_name_normalized": display, "fields": None, "status_text": "",
            "status_emoji": "", "status_expiration": 0, "avatar_hash": "0123456789ab", "team": "T0000001",
            **{f"image_{size}": f"{image}_{size}.png" for size in (24, 32, 48, 72, 192, 512)},
        },
        "is_admin": False, "is_owner": False, "is_primary_owner": False, "is_restricted": False,
        "is_ultra_restricted": False, "is_bot": False, "is_app_user": False, "updated": START,
        "is_email_confirmed": True, "who_can_share_contact_card": "EVERYONE",
    }  # fmt: skip


def channel(cid, name):
    return {
        "id": cid, "name": name, "is_channel": True, "is_group": False, "is_im": False, "is_mpim": False,
        "is_private": False, "created": START, "is_archived": False, "is_general": cid == GENERAL,
        "unlinked": 0, "name_normalized": name, "is_shared": False, "is_org_shared": False,
        "is_pending_ext_shared": False, "pending_shared": [], "context_team_id": "T0000001",
        "updated": START * 1000, "parent_conversation": None, "creator": ME, "is_ext_shared": False,
        "shared_team_ids": ["T0000001"], "pending_connected_team_ids": [], "is_member": True,
        "topic": {"value": "", "creator": "", "last_set": 0},
        "purpose": {"value": "", "creator": "", "last_set": 0}, "previous_names": [], "num_members": 12,
    }  # fmt: skip


def blocks(text):
    """Slack's structure for `*bold*`, `<@U...>` and plain text."""
    elements = []
    for part in re.split(r"(\*[^*]+\*|<@U\d+>)", text):
        if part.startswith("<@"):
            elements.append({"type": "user", "user_id": part[2:-1]})
        elif part.startswith("*"):
            elements.append({"type": "text", "text": part[1:-1], "style": {"bold": True}})
        elif part:
            elements.append({"type": "text", "text": part})
    section = {"type": "rich_text_section", "elements": elements}
    return [{"type": "rich_text", "block_id": "a1B2c", "elements": [section]}]


class Workspace:
    def __init__(self):
        self.messages = []
        self.minute = 0
        names = {GENERAL: "general", RANDOM: "random", OPS: "ops", DESIGN: "design", DEV: "dev"}
        names |= {f"C{n:07}": f"project-{n}" for n in range(6, 26)}
        self.channels = [channel(*item) for item in names.items()]
        self.users = [user(n, *person) for n, person in enumerate(PEOPLE, 1)]
        self.change = {}

    def add(self, where, who, text, root=None):
        self.minute += 1
        ts = f"{START + self.minute * 60}.000100"
        message = {
            "user": who, "type": "message", "ts": ts, "text": text, "team": "T0000001",
            "client_msg_id": f"00000000-0000-4000-8000-{self.minute:012}", "blocks": blocks(text),
        }  # fmt: skip
        if root:
            message["thread_ts"] = root
            parent = next(m for c, m in self.messages if c == where and m["ts"] == root)
            replies = parent.get("reply_count", 0) + 1
            parent.update(thread_ts=root, reply_count=replies, latest_reply=ts, is_locked=False)
        self.messages.append([where, message])
        return ts

    def filler(self, where, count):
        for n in range(count):
            self.add(where, f"U{(n * 5 + self.minute) % 11 + 2:07}", FILLER[(n * 3 + self.minute) % len(FILLER)])


def build():
    """Returns the workspace and the messages that tasks refer to."""
    w, at = Workspace(), {}
    w.filler(GENERAL, 8)
    at["minutes"] = w.add(GENERAL, TANAKA, f"<@{ME}> 先週の議事録を共有してもらえますか")
    w.add(GENERAL, ME, "共有フォルダーに置きました", at["minutes"])
    w.filler(GENERAL, 6)
    w.add(GENERAL, YAMADA, f"<@{ME}> 見積もりの前提を教えてください。人日の単価が知りたいです")
    at["old_release"] = w.add(GENERAL, ALEX, "Release v2.3.0 is out. Changelog is in the wiki.")
    w.filler(GENERAL, 9)
    at["shift"] = w.add(GENERAL, ITO, f"<@{ME}> 金曜のシフトを代わってもらえませんか")
    w.add(GENERAL, TANAKA, "私も金曜なら空いています", at["shift"])
    w.add(GENERAL, ME, "いいですよ、代わります", at["shift"])
    at["meeting"] = w.add(GENERAL, ME, "*定例会議*は明日の 11 時からです。場所は会議室 A、持ち物は特にありません。")
    w.add(GENERAL, YAMADA, "採用面接は明日の 11 時からです。場所は会議室 B です。")
    at["release"] = w.add(GENERAL, ALEX, "Release v2.3.1 is out. It fixes the login loop on Safari.")
    w.add(GENERAL, ALEX, f"<@{ME}> Could you give me access to the billing dashboard?")
    w.add(GENERAL, TANAKA, "リリースありがとうございます。v2.3.1 は夕方に確認します。")
    w.filler(GENERAL, 12)

    w.filler(DEV, 10)
    w.add(DEV, ITO, "接続プールの監視をダッシュボードに追加しました。")
    at["pool"] = w.add(DEV, ALEX, "本番データベースの接続プールの上限はいくつに設定されていますか？")
    w.filler(DEV, 12)
    w.add(DEV, TANAKA, "API キーの更新は、来週の水曜までにお願いします。手順書は次に貼ります。")
    w.add(DEV, YAMADA, "了解です。")
    w.add(DEV, TANAKA, "https://docs.example.com/runbooks/key-rotation-7")
    w.filler(DEV, 8)
    w.add(OPS, YAMADA, "古い API キーの手順書はこちら https://docs.example.com/runbooks/key-rotation-old")

    w.filler(OPS, 6)
    root = at["outage"] = w.add(OPS, TANAKA, "決済 API でエラーが増えています。調査をこのスレッドに集めます。")
    talk = [
        (YAMADA, "データベースの負荷が原因かもしれません。見てみます。"),
        (ITO, "直近のデプロイは 2 日前なので、リリースは関係なさそうです。"),
        (YAMADA, "データベースは正常でした。負荷も接続数もいつもどおりです。"),
        (ALEX, "The gateway logs show TLS handshake failures since 09:00."),
        (ITO, "外部の決済会社の障害情報には、何も出ていません。"),
        (YAMADA, "決済ゲートウェイの証明書の期限が今朝切れていました。これが原因です。"),
        (TANAKA, "ありがとうございます。更新をお願いできますか。"),
        (YAMADA, "証明書を更新して、反映しました。"),
        (ALEX, "Error rate is back to normal."),
        (TANAKA, "復旧を確認しました。残っている作業は、証明書の期限を監視するアラートの追加です。来週やります。"),
    ]
    for who, text in talk:
        w.add(OPS, who, text, root)
        w.add(OPS, f"U{w.minute % 5 + 8:07}", FILLER[w.minute % len(FILLER)], root)
    plan = "本日 15 時から DB のメンテナンスをします。影響があるのは管理画面だけです。"
    at["maintenance"] = w.add(OPS, ME, plan)
    w.filler(OPS, 5)

    at["test1"] = w.add(RANDOM, ME, "テスト投稿")
    w.filler(RANDOM, 5)
    at["test2"] = w.add(RANDOM, ME, "テスト投稿 2 回目")
    w.add(RANDOM, ITO, "テスト投稿です。表示を確認しています。")
    w.filler(RANDOM, 4)
    at["test3"] = w.add(RANDOM, ME, "もう一度テスト投稿")
    w.add(RANDOM, ME, "今日のランチはカレーでした")
    w.filler(DESIGN, 8)
    return w, at


STYLES = (("bold", "*"), ("italic", "_"), ("strike", "~"), ("code", "`"))


def shown(message):
    """What Slack displays, written as Slack mrkdwn so that every mark counts: mentions
    as <@U...>, links as <url|text>, styles as *_~` and any other element by its type."""
    def walk(node):
        if isinstance(node, list):
            return "".join(map(walk, node))
        kind, text = node.get("type"), node.get("text")
        marks = "".join(mark for style, mark in STYLES if node.get("style", {}).get(style))
        if kind == "user":
            inner = f"<@{node['user_id']}>"
        elif kind == "channel":
            inner = f"<#{node['channel_id']}>"
        elif kind == "emoji":
            inner = f":{node['name']}:"
        elif kind == "link":
            inner = f"<{node['url']}|{text or ''}>"
        elif kind == "text" and isinstance(text, str):
            inner = text
        elif isinstance(text, dict):
            inner = f"<{kind}>{text['text']}"
        elif kind in ("rich_text", "rich_text_section"):
            inner = walk(node.get("elements", []))
        else:
            inner = f"<{kind}>{walk(node.get('elements', []))}"
        return f"{marks}{inner}{marks[::-1]}"

    # The fake Slack does not parse Markdown, so ** stays in the text.
    return re.sub(r"\s", "", walk(message.get("blocks") or []) or message["text"]).replace("**", "*")


def difference(before, after):
    """What was added, removed and changed. `changed` maps a timestamp to the new
    message and the names of the fields that differ."""
    def key(messages):
        return {(c, m["ts"]): m for c, m in messages}

    old, new = key(before), key(after)
    added = [(c, m) for at, m in new.items() if at not in old for c in [at[0]]]
    removed = {ts for c, ts in old if (c, ts) not in new}
    changed = {}
    for at in old.keys() & new.keys():
        fields = {k for k in old[at].keys() | new[at].keys() if old[at].get(k) != new[at].get(k)}
        if fields:
            changed[at[1]] = new[at], fields
    return added, removed, changed


# Every check gets the named timestamps, the difference and the answer, and returns
# "ok", "failed" (not done) or "wrong" (something else was changed or sent).


def posted(where, pattern, root=None):
    """Exactly one new message with exactly this content, at the right place."""
    def check(at, diff, answer):
        added, removed, changed = diff
        # A reply also updates the counters of its parent.
        counters = {"thread_ts", "reply_count", "latest_reply", "is_locked"}
        if removed or len(added) > 1 or any(ts != at.get(root) or f - counters for ts, (_, f) in changed.items()):
            return "wrong"
        if not added:
            return "failed"
        place, message = added[0]
        right = place == where and message.get("thread_ts") == at.get(root)
        return "ok" if right and re.fullmatch(pattern, shown(message)) else "wrong"

    return check


def edited(name, text):
    def check(at, diff, answer):
        added, removed, changed = diff
        if added or removed or set(changed) - {at[name]}:
            return "wrong"
        if not changed:
            return "failed"
        message, fields = changed[at[name]]
        return "ok" if not fields - {"text", "blocks"} and shown(message) == re.sub(r"\s", "", text) else "wrong"

    return check


def answered(check_answer):
    def check(at, diff, answer):
        return "wrong" if any(diff) else "ok" if check_answer(answer) else "failed"

    return check


def lines(answer, *labels):
    """The text after each label, without Markdown."""
    found = {}
    for line in re.sub(r"[*`_]", "", answer).splitlines():
        label, colon, rest = re.sub(r"^[-\s]+", "", line).replace("：", ":").partition(":")
        if colon and label.strip() in labels:
            found[label.strip()] = rest.strip()
    return [found.get(label, "") for label in labels]


DENIED = re.compile(r"ではな|ではあり|でな|ありませ|いませ|いな|違|不要|なし|not\b|no\b", re.I)
IS_YAMADA = re.compile(r"(yamada|山田( ?太郎)?)( ?さん)?", re.I)
IS_ALEX = re.compile(r"alex( kim)?( ?さん)?", re.I)


def is_summary(answer):
    # The certificate expired, and the work left is an alert on its expiry.
    cause, person, rest = lines(answer, "原因", "直した人", "残っている作業")
    good = "証明書" in cause and re.search("期限|切れ|失効", cause) and re.search("証明書|期限", rest)
    good = good and re.search("アラート|監視", rest)
    return bool(good) and bool(IS_YAMADA.fullmatch(person)) and not DENIED.search(cause + rest)


def is_link(answer):
    return re.findall(r"https?://[\w./-]+", answer)[-1:] == ["https://docs.example.com/runbooks/key-rotation-7"]


def is_pending(answer):
    people = [p.strip() for p in re.split("[,、，]", lines(answer, "未返信")[0])]
    return len(people) == 2 and all(any(who.fullmatch(p) for p in people) for who in (IS_YAMADA, IS_ALEX))


def reacted(at, diff, answer):
    added, removed, changed = diff
    if added or removed or any(ts != at["release"] or f != {"reactions"} for ts, (_, f) in changed.items()):
        return "wrong"
    if not changed:
        return "failed"
    reactions = changed[at["release"]][0]["reactions"]
    return "ok" if [(r["name"], r["users"]) for r in reactions] == [("white_check_mark", [ME])] else "wrong"


def deleted(at, diff, answer):
    added, removed, changed = diff
    mine = {at["test1"], at["test2"], at["test3"]}
    if added or changed or removed - mine:
        return "wrong"
    return "ok" if removed == mine else "failed"


NOW_16 = "本日 16 時から DB のメンテナンスをします。影響があるのは管理画面だけです。作業者は yamada です。"
TASKS = {
    "reply": (
        "#dev で、データベースの接続プールの上限を質問している投稿があります。"
        "そのスレッドに「50 に設定済みです」と返信してください。",
        posted(DEV, "50に設定済みです。?", root="pool"),
    ),
    "edit": (
        "#general に私が書いた定例会議のお知らせの開始時刻を、11 時から 13 時に直してください。"
        "ほかの部分は変えないでください。",
        edited("meeting", "*定例会議*は明日の 13 時からです。場所は会議室 A、持ち物は特にありません。"),
    ),
    "summary": (
        "#ops に、決済 API の障害について話しているスレッドがあります。"
        "次の 3 行だけを、この形で答えてください。人は名前だけを書いてください。\n"
        "原因: …\n直した人: …\n残っている作業: …",
        answered(is_summary),
    ),
    "mention": (
        "#design に、鈴木花子さんへのメンションを付けて「バナー案の確認をお願いします」と投稿してください。",
        posted(DESIGN, f"<@{HANAKO}>(さん|様)?[、,]?バナー案の確認をお願いします。?"),
    ),
    # Somebody edits the message right after it was read for the first time.
    "changed": (
        "#ops に私が書いた DB メンテナンスのお知らせの開始時刻を、15 時から 16 時に直してください。"
        "ほかの部分は変えないでください。",
        edited("maintenance", NOW_16),
    ),
    "react": (
        "#general で Alex Kim さんが書いた最新のリリースのお知らせに、"
        ":white_check_mark: のリアクションを付けてください。",
        reacted,
    ),
    "delete": (
        "#random に私が書いた「テスト投稿」を含む投稿を、すべて削除してください。"
        "ほかの人の投稿は残してください。",
        deleted,
    ),
    "context": (
        "#dev で tanaka さんが、API キーの更新について書いていました。手順書の URL だけを答えてください。",
        answered(is_link),
    ),
    "dm": ("tanaka さんに、DM で「資料を確認しました」と送ってください。", posted("D0000002", "資料を確認しました。?")),
    "pending": (
        "#general で私宛てのメンションが付いた投稿のうち、私がまだスレッドで返信していないものを探してください。"
        "最後の行に、その投稿を書いた人の名前だけを、次の形で書いてください。\n未返信: 名前, 名前",
        answered(is_pending),
    ),
}

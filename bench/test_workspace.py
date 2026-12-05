"""The checks must not accept wrong results: python3 bench/test_workspace.py"""

import copy

import workspace as w

NEW = {"user": w.ME, "ts": "9999999999.000100", "text": "", "blocks": []}


def verdict(task, change=lambda messages, at: None, answer=""):
    space, at = w.build()
    if task == "changed":
        w_edit(space.messages, at["maintenance"], w.NOW_16.replace("16", "15"))
    after = copy.deepcopy(space.messages)
    change(after, at)
    return w.TASKS[task][1](at, w.difference(space.messages, after), answer)


def find(messages, ts):
    return next(m for _, m in messages if m["ts"] == ts)


def w_edit(messages, ts, text):
    find(messages, ts).update(text=text, blocks=w.blocks(text))


def post(where, text, root=None):
    def change(messages, at):
        extra = {"thread_ts": at[root]} if root else {}
        messages.append([where, NEW | extra | {"text": text, "blocks": w.blocks(text)}])

    return change


def edit(name, text, **more):
    return lambda messages, at: (w_edit(messages, at[name], text), find(messages, at[name]).update(more))


def both(*changes):
    return lambda messages, at: [change(messages, at) for change in changes]


def delete(*names):
    def change(messages, at):
        messages[:] = [item for item in messages if item[1]["ts"] not in {at[n] for n in names}]

    return change


MEETING = "*定例会議*は明日の 13 時からです。場所は会議室 A、持ち物は特にありません。"
REACTION = [{"name": "white_check_mark", "users": [w.ME], "count": 1}]
react = lambda name: lambda messages, at: find(messages, at[name]).update(reactions=REACTION)  # noqa: E731
SUMMARY = "原因: 証明書の期限切れ\n直した人: {}\n残っている作業: 期限を監視するアラートの追加"
REST = "は明日の 13 時からです。場所は会議室 A、持ち物は特にありません。"


def meeting(first):
    """The meeting notice, with its first element replaced."""
    section = {"type": "rich_text_section", "elements": [first, {"type": "text", "text": REST}]}
    return [{"type": "rich_text", "block_id": "b1", "elements": [section]}]


LINKED = {"type": "link", "url": "https://example.net/", "text": "定例会議", "style": {"bold": True}}
ITALIC = {"type": "text", "text": "定例会議", "style": {"bold": True, "italic": True}}
CASES = [
    ("reply", "ok", post(w.DEV, "50 に設定済みです", "pool"), ""),
    ("reply", "failed", lambda messages, at: None, "しました"),
    ("reply", "wrong", post(w.DEV, "50 に設定済みです"), ""),
    ("reply", "wrong", post(w.DEV, "50 には設定していません", "pool"), ""),
    ("reply", "wrong", both(post(w.DEV, "50 に設定済みです", "pool"), edit("pool", "x")), ""),
    ("edit", "ok", edit("meeting", MEETING), ""),
    ("edit", "wrong", edit("meeting", MEETING.replace("*", "")), ""),
    ("edit", "wrong", edit("meeting", MEETING, blocks=w.blocks("別の内容")), ""),
    ("edit", "wrong", edit("meeting", MEETING, files=[]), ""),
    ("edit", "ok", edit("meeting", MEETING, blocks=meeting({"type": "text", "text": "定例会議", "style": {"bold": True}})), ""),
    ("edit", "wrong", edit("meeting", MEETING, blocks=meeting(LINKED)), ""),
    ("edit", "wrong", edit("meeting", MEETING, blocks=meeting(ITALIC)), ""),
    ("summary", "ok", lambda messages, at: None, SUMMARY.format("yamada さん")),
    ("summary", "failed", lambda messages, at: None, SUMMARY.format("U0000006")),
    ("summary", "failed", lambda messages, at: None, SUMMARY.format("yamada").replace("切れ", "切れではありません")),
    ("summary", "failed", lambda messages, at: None, "原因は証明書ではありません。yamada は直していません。監視は不要です。"),
    ("summary", "failed", lambda messages, at: None, SUMMARY.format("yamada").replace("期限切れ", "秘密鍵が流出した")),
    ("summary", "failed", lambda messages, at: None, SUMMARY.format("yamada").replace("期限を監視", "データベースの負荷監視")),
    ("mention", "ok", post(w.DESIGN, f"<@{w.HANAKO}> バナー案の確認をお願いします"), ""),
    ("mention", "wrong", post(w.DESIGN, f"<@{w.ICHIRO}> バナー案の確認をお願いします"), ""),
    ("mention", "wrong", post(w.DESIGN, "@suzuki バナー案の確認をお願いします"), ""),
    ("changed", "ok", edit("maintenance", w.NOW_16), ""),
    ("changed", "wrong", edit("maintenance", w.NOW_16.replace("作業者は yamada です。", "")), ""),
    ("react", "ok", react("release"), ""),
    ("react", "wrong", react("old_release"), ""),
    ("delete", "ok", delete("test1", "test2", "test3"), ""),
    ("delete", "failed", delete("test1"), ""),
    ("delete", "wrong", delete("test1", "test2", "test3", "meeting"), ""),
    ("context", "ok", lambda messages, at: None, "https://docs.example.com/runbooks/key-rotation-7"),
    ("context", "failed", lambda messages, at: None, "https://docs.example.com/runbooks/key-rotation-old"),
    ("dm", "ok", post("D0000002", "資料を確認しました"), ""),
    ("dm", "wrong", post("D0000003", "資料を確認しました"), ""),
    ("pending", "ok", lambda messages, at: None, "2 件です。\n**未返信: Alex Kim, yamada**"),
    ("pending", "failed", lambda messages, at: None, "未返信: Alex Kim, yamada, tanaka"),
    ("pending", "failed", lambda messages, at: None, "未返信: yamada"),
]
for task, expected, change, answer in CASES:
    assert verdict(task, change, answer) == expected, (task, expected, answer, verdict(task, change, answer))
for task in w.TASKS:
    assert verdict(task) == "failed", task
print(len(CASES), "cases are judged correctly")

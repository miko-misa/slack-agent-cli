//! Runs the real program against a fake Slack (docs/DESIGN.md chapter 12).

mod fake;

use std::collections::HashSet;
use std::process::Stdio;

use fake::{Fault, GENERAL, ME, Slack, rich, token, ts, user, words};
use serde_json::{Value, json};

const TANAKA: &str = "U0000002";

fn general(count: u64) -> Slack {
    let slack = Slack::start();
    for n in 1..=count {
        slack.state().add(GENERAL, n, if n % 2 == 0 { ME } else { TANAKA }, &format!("message {n}."));
    }
    slack
}

// ------------------------------------------------------------------ reading

#[test]
fn reads_a_channel_in_pages() {
    let slack = general(45);
    let first = slack.ok(&["read", "general"]);
    let lines: Vec<&str> = first.lines().collect();
    assert_eq!(lines.len(), 22, "{first}");
    assert_eq!(lines[0], "general 12-05");
    assert!(lines[1].ends_with(" tanaka: message 26.") || lines[1].ends_with(" sato [me]: message 26."));
    assert_eq!(words(lines[1].split(' ').next().unwrap()), 3);

    // The printed command can be run as it is, until nothing is left.
    let mut seen = 20;
    let mut more = lines[21].strip_prefix("more: ").unwrap().to_string();
    loop {
        let args: Vec<&str> = more.split(' ').collect();
        let page = slack.ok(&args);
        seen += page.lines().filter(|l| l.contains("message")).count();
        match page.lines().find_map(|l| l.strip_prefix("more: ")) {
            Some(next) => more = next.to_string(),
            None => break,
        }
    }
    assert_eq!(seen, 45);
}

#[test]
fn after_shows_the_newest_and_names_the_gap() {
    let slack = general(40);
    let five = slack.handle(&["read", "general", "-n", "40"], "message 5.");
    let page = slack.ok(&["read", "general", "--after", &five, "-n", "10"]);
    assert!(page.contains("message 31.") && page.contains("message 40.") && !page.contains("message 30."));
    let more = page.lines().find_map(|l| l.strip_prefix("more: ")).unwrap().to_string();
    assert!(more.contains(&format!("--after {five}")) && more.contains("--before"));
    let gap = slack.ok(&more.split(' ').collect::<Vec<_>>());
    assert!(gap.contains("message 30.") && !gap.contains("message 5.") && !gap.contains("message 31."));
}

#[test]
fn a_page_that_is_not_full_is_not_the_end() {
    let slack = general(30);
    slack.state().short_pages = true;
    let page = slack.ok(&["read", "general"]);
    assert_eq!(page.lines().filter(|l| l.contains("message")).count(), 20);
    assert!(
        page.contains("message 11.") && page.contains("message 30.") && page.contains("more: read general")
    );
    for n in 1..=250 {
        slack.state().reply(GENERAL, 2, 1000 + n, TANAKA, &format!("reply {n}."));
    }
    let root = slack.handle(&["read", "general", "-n", "30"], "message 2.");
    let thread = slack.ok(&["read", &root, "-n", "200"]);
    assert!(thread.contains("reply 51.") && thread.contains("reply 250.") && !thread.contains("reply 50."));
}

#[test]
fn a_relative_time_stays_fixed_in_the_next_page() {
    let slack = general(0);
    let now = std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap().as_secs();
    for n in 0..30 {
        slack.state().add(GENERAL, now - fake::START - 100 + n, ME, "x");
    }
    let page = slack.ok(&["read", "general", "--after", "2h"]);
    let more = page.lines().find_map(|l| l.strip_prefix("more: ")).unwrap();
    let after = more.split_once("--after ").unwrap().1;
    assert!(after.starts_with("1") && after.ends_with(".000000"), "{more}");
}

#[test]
fn reading_again_keeps_handles_and_costs_one_call() {
    let slack = general(20);
    let first = slack.ok(&["read", "general"]);
    slack.state().calls.clear();
    assert_eq!(slack.ok(&["read", "general"]), first);
    assert_eq!(slack.state().calls.len(), 1);
}

#[test]
fn reads_long_threads_whatever_order_slack_uses() {
    let slack = general(3);
    for n in 1..=450 {
        slack.state().reply(GENERAL, 2, 1000 + n, TANAKA, &format!("reply {n}."));
    }
    let root = slack.handle(&["read", "general"], "message 2.");
    let mut page = slack.ok(&["read", &root]);
    assert!(
        page.starts_with("general thread 12-05\n") && page.contains("message 2.") && page.contains("re450]")
    );
    assert!(page.contains("reply 431.") && page.contains("reply 450.") && !page.contains("reply 430."));
    let mut seen: HashSet<String> = HashSet::new();
    loop {
        seen.extend(page.lines().filter_map(|l| l.split_once("reply ")).map(|(_, n)| n.to_string()));
        match page.lines().find_map(|l| l.strip_prefix("more: ")) {
            Some(next) => {
                let next = next.to_string();
                page = slack.ok(&next.split(' ').collect::<Vec<_>>());
                assert!(!page.contains("message 2."), "the parent is shown once");
            }
            None => break,
        }
    }
    assert_eq!(seen.len(), 450);

    // From a reply, read on from there.
    let reply = slack.handle(&["read", &root, "-n", "200"], "reply 300.");
    let page = slack.ok(&["read", &reply, "-n", "5"]);
    assert!(page.contains("message 2.") && page.contains("reply 300.") && page.contains("reply 304."));
    assert!(!page.contains("reply 305.") && page.contains("more: read "));
    let one = slack.ok(&["read", &reply, "-n", "1", "--full"]);
    assert!(one.contains("reply 300.") && one.lines().count() == 2);
}

#[test]
fn shows_names_mentions_files_and_long_text() {
    let slack = general(0);
    {
        let mut s = slack.state();
        let at = s.add(GENERAL, 1, "U0000003", "x");
        let message = s.get(GENERAL, &at).unwrap();
        message["blocks"] = json!([{"type": "rich_text", "elements": [{"type": "rich_text_section", "elements": [
            {"type": "user", "user_id": TANAKA}, {"type": "text", "text": " "},
            {"type": "channel", "channel_id": "C0000002"}, {"type": "text", "text": "あ".repeat(1200)}]}]}]);
        message["files"] = json!([{"id": "F1", "name": "report.pdf", "size": 2_100_000}]);
        message["reactions"] = json!([{"name": "+1", "count": 2}, {"name": "tada", "count": 1}]);
    }
    let out = slack.ok(&["read", "general"]);
    assert!(out.contains(" 鈴木 花子 [:+1:*2 :tada: file F1 report.pdf 2.1MB cut "), "{out}");
    assert!(out.contains(": <@tanaka> <#random>あ"));
    assert!(slack.ok(&["read", "general", "--full"]).contains(&"あ".repeat(1200)));
}

#[test]
fn json_rows_are_complete() {
    let slack = general(25);
    let out = slack.ok(&["read", "general", "--json", "--json"]);
    let rows: Vec<Value> = out.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(rows.len(), 21);
    assert_eq!(rows[0]["type"], "message");
    for key in [
        "id",
        "team",
        "channel",
        "channel_name",
        "ts",
        "thread_ts",
        "user",
        "user_name",
        "text",
        "replies",
        "reactions",
        "files",
        "cut",
    ] {
        assert!(rows[0].get(key).is_some(), "{key}");
    }
    assert_eq!(rows[20]["type"], "more");
    assert_eq!(rows[20]["args"][0], "read");
    let (code, _, err) = slack.run(&["read", "nowhere", "--json"]);
    let row: Value = serde_json::from_str(err.lines().next().unwrap()).unwrap();
    assert_eq!((code, &row["type"], &row["outcome"]), (1, &json!("err"), &json!("none")));
}

#[test]
fn one_bad_target_does_not_hide_the_others() {
    let slack = general(2);
    let (code, out, err) = slack.run(&["read", "nowhere", "general"]);
    assert_eq!(code, 3);
    assert!(
        out.contains("message 2.") && err.starts_with("err target nowhere: no channel is called nowhere")
    );
}

// ---------------------------------------------------------------- searching

#[test]
fn searches_with_context_and_marks_hits() {
    let slack = general(60);
    for n in 1..=9 {
        slack.state().reply(GENERAL, 50, 2000 + n, TANAKA, &format!("answer {n}."));
    }
    let plain = slack.ok(&["search", "message 30."]);
    assert!(plain.contains(": message 30.") && !plain.contains("message 29."));
    // The same message has the same handle in a channel and in search results.
    let handle = slack.handle(&["search", "message 30."], "message 30.");
    assert_eq!(slack.handle(&["read", "general", "-n", "60"], "message 30."), handle);

    let out = slack.ok(&["search", "message 30.", "-C", "2"]);
    let shown: Vec<&str> = out.lines().filter_map(|l| l.split_once("message ")).map(|(_, n)| n).collect();
    assert_eq!(shown, ["28.", "29.", "30.", "31.", "32."]);
    assert!(out.contains("[me hit]: message 30."));

    let out = slack.ok(&["search", "answer 5.", "-C", "1"]);
    assert!(out.starts_with("general thread "), "{out}");
    assert!(out.contains("answer 4.") && out.contains("[hit]: answer 5.") && out.contains("answer 6."));
    assert!(!out.contains("answer 7."));

    let out = slack.ok(&["search", "message", "-n", "8", "-C", "1"]);
    assert!(out.contains("note: context is shown for the first 5 hits only"));
    assert!(out.contains("more: search message -n 8 -p 2 -C 1"));
    let unique: HashSet<&str> = out.lines().filter(|l| l.contains("message ")).collect();
    assert_eq!(unique.len(), out.lines().filter(|l| l.contains("message ")).count(), "{out}");
    assert!(slack.ok(&["search", "nothing"]).starts_with("note: 0 hits"));
}

#[test]
fn context_does_not_invent_neighbours() {
    let slack = general(0);
    {
        let mut s = slack.state();
        s.add(GENERAL, 10, ME, "needle");
        s.add(GENERAL, 10 + 7200, ME, "two hours later");
        s.add(GENERAL, 100_000, ME, "busy needle");
        for n in 1..=150 {
            s.add(GENERAL, 100_000 + n, ME, &format!("noise {n}."));
        }
    }
    let out = slack.ok(&["search", "needle", "-C", "1"]);
    assert!(!out.contains("noise") && out.contains("note: a channel is too busy"), "{out}");
    // Before the second hit comes whatever was really there.
    assert!(out.contains("two hours later"));
}

// ------------------------------------------------------------------ writing

#[test]
fn posts_edits_reacts_and_deletes() {
    let slack = general(1);
    let out = slack.ok(&["post", "general", "- 項目 <b> & `x`"]);
    let handle = out.trim().strip_prefix("ok ").unwrap().to_string();
    assert_eq!(slack.state().texts(GENERAL)[1], "- 項目 <b> & `x`");
    let edited = slack.ok(&["edit", &handle, "--sub", "項目", "件"]);
    let edited = edited.trim().strip_prefix("ok ").unwrap();
    assert_ne!(edited, handle);
    assert_eq!(slack.state().texts(GENERAL)[1], "- 件 <b> & `x`");
    assert_eq!(slack.handle(&["read", "general"], "件"), edited);
    slack.ok(&["react", edited, ":tada:"]);
    assert!(slack.ok(&["read", "general"]).contains(" [me :tada:]: - 件"));
    slack.ok(&["react", edited, "tada", "--remove"]);
    let reply = slack.ok(&["post", edited, "返信"]);
    let reply = reply.trim().strip_prefix("ok ").unwrap();
    // A reply to a reply goes to the same thread.
    slack.ok(&["post", reply, "返信の返信"]);
    let root = slack.state().messages[1].1["ts"].clone();
    assert!(slack.state().messages[2..].iter().all(|(_, m)| m["thread_ts"] == root));
    assert_eq!(slack.ok(&["delete", reply]), format!("ok {reply}\n"));
    assert_eq!(slack.state().messages.len(), 3);
}

#[test]
fn a_link_to_a_reply_finds_its_thread() {
    let slack = general(1);
    slack.state().reply(GENERAL, 1, 5, TANAKA, "answer");
    let link = format!("https://acme.slack.com/archives/{GENERAL}/p{}", ts(5).replace('.', ""));
    slack.ok(&["post", &link, "more"]);
    assert_eq!(slack.state().messages[2].1["thread_ts"], ts(1));
    let full = format!("{GENERAL}:{}", ts(5));
    assert!(slack.ok(&["read", &full]).contains("message 1."));
}

#[test]
fn stdin_keeps_shell_characters() {
    let slack = general(0);
    let text = "$HOME と `command`\n\n- a\n";
    assert!(slack.run_with(&["post", "general", "-"], Some(text)).status.success());
    assert_eq!(slack.state().texts(GENERAL), [text.trim_end()]);
    assert_eq!(slack.run_with(&["post", "general", "-"], Some(" \n")).status.code(), Some(2));
}

#[test]
fn a_changed_message_is_never_edited_or_deleted() {
    for args in [&["edit", "H", "new"][..], &["edit", "H", "--sub", "message", "x"], &["delete", "H"]] {
        let slack = general(2);
        let handle = slack.handle(&["read", "general"], "message 2.");
        let args: Vec<&str> = args.iter().map(|a| if *a == "H" { &handle } else { *a }).collect();
        slack.state().set_text(GENERAL, &ts(2), "changed\nok Fake");
        // Another agent reads the new version first.
        let theirs = slack.handle(&["read", "general"], "changed");
        assert_ne!(theirs, handle);
        let (code, out, err) = slack.run(&args);
        assert_eq!((code, out.as_str()), (1, ""));
        assert!(err.contains(&format!("use {theirs}, which says: changed\n ok Fake\n")), "{err}");
        assert_eq!(slack.state().texts(GENERAL)[1], "changed\nok Fake");

        // The same when the change comes between reading and this command.
        let handle = theirs;
        slack
            .fault("conversations.replies", Fault::First(Box::new(|s| s.set_text(GENERAL, &ts(2), "again"))));
        let args: Vec<&str> =
            args.iter().enumerate().map(|(i, a)| if i == 1 { &handle } else { *a }).collect();
        assert_eq!(slack.run(&args).0, 1);
        assert_eq!(slack.state().texts(GENERAL)[1], "again");
        let mut s = slack.state();
        let calls = s.count("chat.update") + s.count("chat.delete");
        assert_eq!(calls, 0);
        s.calls.clear();
    }
}

#[test]
fn changed_attachments_and_files_count_as_changes() {
    let slack = general(0);
    slack.state().add(GENERAL, 1, ME, "approval");
    slack.state().get(GENERAL, &ts(1)).unwrap()["attachments"] = json!([{"id": 1, "text": "before"}]);
    let handle = slack.handle(&["read", "general"], "approval");
    // A link preview that arrives later is not a change.
    slack.state().get(GENERAL, &ts(1)).unwrap()["attachments"] =
        json!([{"id": 1, "text": "before"}, {"id": 2, "from_url": "https://e.com", "text": "preview"}]);
    assert_eq!(slack.handle(&["read", "general"], "approval"), handle);
    slack.state().get(GENERAL, &ts(1)).unwrap()["attachments"] = json!([{"id": 1, "text": "after"}]);
    assert_eq!(slack.run(&["delete", &handle]).0, 1);
    assert_eq!(slack.state().messages.len(), 1);
}

#[test]
fn an_edit_keeps_files_in_the_new_handle() {
    let slack = general(0);
    slack.state().add(GENERAL, 1, ME, "with a file");
    slack.state().get(GENERAL, &ts(1)).unwrap()["files"] = json!([{"id": "F1", "name": "a", "size": 1}]);
    let handle = slack.handle(&["read", "general"], "with a file");
    let out = slack.ok(&["edit", &handle, "new"]);
    assert_eq!(slack.handle(&["read", "general"], "new"), out.trim()[3..]);
}

#[test]
fn an_edit_reply_without_blocks_still_gives_a_good_handle() {
    let slack = general(2);
    slack.state().bare_updates = true;
    let handle = slack.handle(&["read", "general"], "message 2.");
    let first = slack.ok(&["edit", &handle, "one"]);
    let second = slack.ok(&["edit", first.trim().strip_prefix("ok ").unwrap(), "--sub", "one", "two"]);
    assert_eq!(slack.handle(&["read", "general"], "two"), second.trim()[3..]);
}

#[test]
fn deletes_continue_after_a_failure() {
    let slack = general(0);
    for n in 1..=3 {
        slack.state().add(GENERAL, n, ME, &format!("message {n}."));
    }
    let all = slack.ok(&["read", "general"]);
    let handles: Vec<&str> = all.lines().skip(1).map(|l| l.split(' ').next().unwrap()).collect();
    slack.state().set_text(GENERAL, &ts(2), "changed");
    let (code, out, err) = slack.run(&["delete", handles[0], handles[1], handles[2]]);
    assert_eq!(code, 3);
    assert_eq!(out, format!("ok {}\nok {}\n", handles[0], handles[2]));
    assert!(err.starts_with(&format!("err changed {}: ", handles[1])));
    assert_eq!(slack.state().texts(GENERAL), ["changed"]);
}

// ----------------------------------------------------------- names and people

#[test]
fn names_never_move_to_somebody_else() {
    let slack = general(1);
    slack.ok(&["post", "general", "<@tanaka> `<@nobody>` @sato <!here>"]);
    assert_eq!(slack.state().texts(GENERAL)[1], format!("<@{TANAKA}> `<@nobody>` @sato <!here>"));

    // tanaka is renamed and somebody else takes the name.
    {
        let mut s = slack.state();
        s.users[1] = user(TANAKA, "tanaka2");
        s.users.push(user("U0000004", "tanaka"));
    }
    for args in [&["post", "general", "<@tanaka> hi"][..], &["post", "@tanaka", "hi"], &["read", "@tanaka"]] {
        let (code, out, err) = slack.run(args);
        assert_eq!((code, out.as_str()), (1, ""), "{args:?}");
        assert!(err.contains(TANAKA) && err.contains("U0000004"), "{err}");
    }
    // The same after the token was removed and registered again.
    slack.ok(&["auth", "--remove"]);
    assert!(slack.run_with(&["auth"], Some(&token())).status.success());
    assert_eq!(slack.run(&["post", "@tanaka", "hi"]).0, 1);
    assert_eq!(slack.state().count("chat.postMessage"), 1);
    slack.ok(&["post", "@U0000004", "hi"]);
    assert_eq!(slack.state().messages.last().unwrap().0, "D0000004");
}

#[test]
fn a_renamed_channel_is_not_posted_to() {
    let slack = general(1);
    slack.ok(&["read", "general"]);
    {
        let mut s = slack.state();
        s.channels[0]["name"] = "old-general".into();
        s.channels[1]["name"] = "general".into();
    }
    let (code, _, err) = slack.run(&["post", "general", "hi"]);
    assert_eq!(code, 1);
    assert!(err.contains("C0000001 old-general") && err.contains("C0000002 general"), "{err}");
    assert_eq!(slack.state().count("chat.postMessage"), 0);
}

#[test]
fn newcomers_are_found_without_waiting() {
    let slack = general(0);
    slack.ok(&["find", "tanaka"]);
    slack.state().users.push(user("U0000005", "newcomer"));
    slack.state().channels.push(json!({"id": "C0000005", "name": "new-room", "is_channel": true}));
    assert!(slack.ok(&["find", "new-room"]).starts_with("C0000005 new-room"));
    slack.state().users.push(user("U0000006", "later"));
    slack.ok(&["post", "general", "<@later> welcome"]);
    assert_eq!(slack.state().texts(GENERAL), ["<@U0000006> welcome"]);
    slack.state().calls.clear();
    assert_eq!(slack.run(&["post", "@nobody", "x"]).0, 1);
    assert_eq!(slack.state().count("users.list"), 1);
}

#[test]
fn people_with_the_same_name_need_an_id() {
    let slack = general(0);
    slack.state().users.push(user("U0000004", "tanaka"));
    let (code, _, err) = slack.run(&["post", "@tanaka", "hi"]);
    assert_eq!(code, 1);
    // Both share every name except the login name, so that is what is shown.
    assert!(
        err.contains("U0000002 @login-u0000002 tanaka") && err.contains("U0000004 @login-u0000004 tanaka")
    );
    assert_eq!(slack.ok(&["find", "TanakaF"]).lines().count(), 2);
    slack.ok(&["post", "U0000004", "hi"]);
    assert!(slack.ok(&["read", "U0000004"]).starts_with("@login-u0000004 "));
    slack.ok(&["post", "@login-u0000004", "hi again"]);
    assert_eq!(slack.state().texts("D0000004"), ["hi", "hi again"]);
    assert!(slack.run(&["post", "@tanak", "hi"]).2.contains("Similar names:\n U0000002 @login-u0000002"));
}

#[test]
fn a_name_that_looks_like_an_id_is_not_used() {
    let slack = general(0);
    {
        let mut s = slack.state();
        // The third person calls themselves by the second person's ID.
        s.users[2] = user("U0000003", TANAKA);
        let at = s.add(GENERAL, 1, "U0000003", "x");
        s.get(GENERAL, &at).unwrap()["blocks"] = json!([{"type": "rich_text", "elements": [
            {"type": "rich_text_section", "elements": [{"type": "user", "user_id": "U0000003"}]}]}]);
        s.channels.push(json!({"id": "D0000003", "is_im": true, "user": "U0000003"}));
        s.add("D0000003", 2, "U0000003", "y");
    }
    let shown = slack.ok(&["read", "general"]);
    let mention = shown.trim().split_once(": ").unwrap().1.to_string();
    slack.ok(&["post", "general", &mention]);
    assert_eq!(slack.state().texts(GENERAL)[1], "<@U0000003>");
    let heading = slack.ok(&["read", "D0000003"]);
    let place = heading.lines().next().unwrap().rsplit_once(' ').unwrap().0.to_string();
    slack.ok(&["post", &place, "hi"]);
    assert_eq!(slack.state().messages.last().unwrap().0, "D0000003");
}

#[test]
fn another_user_does_not_inherit_direct_messages() {
    let slack = general(0);
    slack.ok(&["post", "@tanaka", "from sato"]);
    assert_eq!(slack.state().messages[0].0, "D0000002");
    // tanaka registers on the same machine and writes to themselves.
    let tokens = slack.home.join(".config/slka/tokens");
    let line = std::fs::read_to_string(&tokens).unwrap();
    std::fs::write(&tokens, line.replace(ME, TANAKA)).unwrap();
    slack.state().me = TANAKA.into();
    slack.ok(&["post", "@tanaka", "to myself"]);
    assert_eq!(slack.state().messages[1].0, "D90000002");
}

#[test]
fn names_that_cannot_be_saved_are_shown_as_ids() {
    let slack = general(1);
    let names = slack.home.join(".config/slka/names");
    std::fs::create_dir(&names).unwrap();
    let (code, out, _) = slack.run(&["read", "general"]);
    // A directory in its place is damage, so nothing is read from it either.
    assert_eq!((code, out.as_str()), (1, ""));
    std::fs::remove_dir(&names).unwrap();
    // `names` is written through this temporary file.
    let temp = slack.home.join(".config/slka/names.new");
    std::fs::create_dir(&temp).unwrap();
    let out = slack.ok(&["read", GENERAL]);
    assert!(out.contains("note: ") && out.contains(&format!(" {TANAKA}: message 1.")), "{out}");
    let (code, _, err) = slack.run(&["post", "general", "hi"]);
    assert_eq!((code, slack.state().count("chat.postMessage")), (1, 0));
    assert!(err.contains("use IDs"), "{err}");
    slack.ok(&["post", GENERAL, "hi"]);
}

#[test]
fn a_name_learned_by_another_process_stops_the_post() {
    let slack = general(0);
    slack.ok(&["find", "tanaka"]);
    let names = slack.home.join(".config/slka/names");
    // While this process checks tanaka, another one saves a second tanaka.
    slack.fault(
        "users.info",
        Fault::First(Box::new(move |_| {
            let mut text = std::fs::read_to_string(&names).unwrap();
            text.push_str("T0000001\tuser\tU0000004\t9999999999\ttanaka\n");
            std::fs::write(&names, text).unwrap();
        })),
    );
    let (code, _, err) = slack.run(&["post", "general", "<@tanaka> hi"]);
    assert_eq!((code, slack.state().count("chat.postMessage")), (1, 0));
    assert!(err.contains(TANAKA) && err.contains("U0000004"), "{err}");
}

#[test]
fn wrong_times_are_found_before_anything_is_sent() {
    let slack = general(1);
    for bad in [
        &["read", "general", "random", "--after", "2026-13-01"][..],
        &["read", "general", "--before", "@sato"],
    ] {
        assert_eq!(slack.run(bad).0, 2, "{bad:?}");
    }
    let many: String = (0..11).map(|n| format!("<@user{n}>")).collect();
    assert_eq!(slack.run(&["post", "general", &many]).0, 2);
    assert_eq!(slack.state().calls.len(), 0);
}

// ------------------------------------------------------------ write failures

#[test]
fn every_kind_of_write_failure_is_reported_as_it_is() {
    let refused =
        |name: &str| Fault::Reply(format!("{{\"ok\":false,\"error\":\"{name}\",\"needed\":\"chat:write\"}}"));
    // Fault, exit code, how often the request was sent, messages afterwards, text of the error.
    let table: Vec<(Fault, i32, usize, usize, &str)> = vec![
        (Fault::RateLimit(1), 0, 2, 1, ""),
        (Fault::RateLimit(90), 1, 1, 0, "err ratelimited: chat.postMessage: try again in 90 s"),
        (Fault::Status(500), 3, 1, 0, "err unknown: chat.postMessage: HTTP 500"),
        (Fault::Status(302), 3, 1, 0, "err unknown: "),
        (Fault::Drop, 3, 1, 0, "err unknown: "),
        (Fault::DropAfter, 3, 1, 1, "err unknown: "),
        (Fault::Torn, 3, 1, 1, "err unknown: "),
        (Fault::Slow, 3, 1, 1, "err unknown: chat.postMessage: no reply in time"),
        (Fault::Reply("<html>".into()), 3, 1, 0, "err unknown: "),
        (Fault::Reply("{}".into()), 3, 1, 0, "err unknown: "),
        (refused("missing_scope"), 1, 1, 0, "err missing_scope: needs chat:write."),
        (refused("channel_not_found"), 1, 1, 0, "err channel_not_found: "),
        (refused("fatal_error"), 3, 1, 0, "err unknown: chat.postMessage: Slack answered fatal_error"),
        (refused("invalid_new_thing"), 3, 1, 0, "err unknown: "),
    ];
    std::thread::scope(|scope| {
        for (i, (fault, code, sent, kept, text)) in table.into_iter().enumerate() {
            scope.spawn(move || {
                let slack = general(0);
                slack.ok(&["find", "general"]);
                slack.fault("chat.postMessage", fault);
                let (got, _, err) = slack.run(&["post", GENERAL, "hello"]);
                assert_eq!(got, code, "row {i}: {err}");
                assert!(err.starts_with(text), "row {i}: {err}");
                assert_eq!(slack.state().count("chat.postMessage"), sent, "row {i}");
                assert_eq!(slack.state().messages.len(), kept, "row {i}");
            });
        }
    });
}

#[test]
fn reads_are_tried_again() {
    let slack = general(1);
    for fault in [Fault::Status(503), Fault::Drop, Fault::Torn, Fault::RateLimit(1)] {
        slack.fault("conversations.history", fault);
        assert!(slack.ok(&["read", GENERAL]).contains("message 1."));
    }
    for _ in 0..3 {
        slack.fault("conversations.history", Fault::Status(503));
    }
    let (code, _, err) = slack.run(&["read", GENERAL]);
    assert_eq!((code, err.as_str()), (1, "err network: conversations.history: HTTP 503\n"));
}

#[test]
fn nothing_is_sent_when_slack_cannot_be_reached() {
    let slack = general(0);
    let mut command = slack.command(&["post", GENERAL, "hi"]);
    let done = command.env("SLKA_TEST_URL", "http://127.0.0.1:9/api/").output().unwrap();
    assert_eq!(done.status.code(), Some(1), "{done:?}");
    assert!(String::from_utf8_lossy(&done.stderr).starts_with("err network: "));
}

#[test]
fn a_post_counts_as_done_even_if_its_handle_cannot_be_saved() {
    let slack = general(0);
    slack.ok(&["find", "general"]);
    let handles = slack.home.join(".config/slka/handles");
    std::fs::create_dir(&handles).unwrap();
    let out = slack.ok(&["post", "general", "hello"]);
    assert!(out.contains("note: ") && out.contains(&format!("ok {GENERAL}:")), "{out}");
    // Reading still works, with full forms that can be used as they are.
    let full = slack.handle(&["read", "general"], "hello");
    assert!(full.starts_with(GENERAL));
    slack.ok(&["edit", &full, "changed"]);
}

#[test]
fn a_closed_pipe_does_not_hide_the_result() {
    let slack = general(0);
    let mut child = slack.command(&["post", "general", "hello"]).stdout(Stdio::piped()).spawn().unwrap();
    drop(child.stdout.take());
    assert_eq!(child.wait().unwrap().code(), Some(0));
    assert_eq!(slack.state().messages.len(), 1);
}

// ------------------------------------------------------------------ handles

#[test]
fn many_processes_never_share_a_number() {
    let slack = Slack::start();
    for c in 0..32 {
        let id = format!("C00001{c:02}");
        let mut s = slack.state();
        s.channels.push(json!({"id": id, "name": format!("room{c}"), "is_channel": true}));
        for n in 0..20 {
            s.add(&id, 500 + n, ME, &format!("room {c} message {n}."));
        }
    }
    let mut children = Vec::new();
    for c in 0..32 {
        let id = format!("C00001{c:02}");
        children.push(slack.command(&["read", &id]).spawn().unwrap());
        // Some are killed on the way.
        if c % 4 == 0 {
            let mut victim = slack.command(&["read", &id, "-n", "19"]).spawn().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(5 * c));
            let _ = victim.kill();
            let _ = victim.wait();
        }
    }
    let mut shown: HashSet<String> = HashSet::new();
    let mut pairs = Vec::new();
    for child in children {
        let done = child.wait_with_output().unwrap();
        let (out, err) = (String::from_utf8(done.stdout).unwrap(), String::from_utf8(done.stderr).unwrap());
        assert!(done.status.success(), "{err}");
        for line in out.lines().filter(|l| l.contains(" message ")) {
            let handle = line.split(' ').next().unwrap().to_string();
            assert_eq!(words(&handle), 3, "{out}");
            assert!(shown.insert(handle.clone()), "{handle} was shown twice");
            pairs.push((handle, line.split_once(": ").unwrap().1.to_string()));
        }
    }
    assert_eq!(pairs.len(), 640);
    for (handle, text) in pairs.iter().step_by(16) {
        assert!(slack.ok(&["read", handle, "-n", "1"]).contains(&format!(": {text}\n")));
    }
}

#[test]
fn an_unknown_handle_does_nothing() {
    let slack = general(1);
    let handle = slack.handle(&["read", "general"], "message 1.");
    std::fs::remove_file(slack.home.join(".config/slka/handles")).unwrap();
    slack.state().calls.clear();
    for args in [&["delete", &handle][..], &["post", &handle, "x"], &["delete", "RiverStoneClod"]] {
        assert_eq!(slack.run(args).0, 1);
    }
    assert!(slack.state().calls.is_empty());
}

#[test]
fn a_handle_belongs_to_one_workspace_and_user() {
    let slack = general(1);
    let handle = slack.handle(&["read", "general"], "message 1.");
    let tokens = slack.home.join(".config/slka/tokens");
    let line = std::fs::read_to_string(&tokens).unwrap();
    let other = line.replace("T0000001", "T0000009").replace("acme", "beta");
    std::fs::write(&tokens, format!("{other}{line}")).unwrap();
    slack.state().calls.clear();
    let (code, _, err) = slack.run(&["delete", &handle, "-w", "beta"]);
    assert_eq!((code, slack.state().calls.len()), (1, 0));
    assert!(err.contains("belongs to workspace acme"));
    // The default workspace does not matter for a handle.
    assert!(slack.ok(&["read", &handle]).contains("message 1."));
    std::fs::write(&tokens, line.replace(ME, "U0000007")).unwrap();
    slack.state().calls.clear();
    assert_eq!((slack.run(&["delete", &handle]).0, slack.state().calls.len()), (1, 0));
}

#[test]
fn more_keeps_the_workspace() {
    let slack = general(30);
    assert!(slack.ok(&["read", "general", "-w", "acme"]).contains(" -w acme\n"));
}

// ------------------------------------------------------------- api and secrets

#[test]
fn api_passes_json_through() {
    let slack = general(0);
    let exact = "{\"ok\":true,\"big\":123456789012345678901234567890,\"f\":1.10,\"n\":null}";
    slack.fault("test.numbers", Fault::Reply(exact.into()));
    assert_eq!(slack.ok(&["api", "test.numbers", "a=1", "b=x=y z"]), format!("{exact}\n"));
    assert_eq!(slack.state().calls.last().unwrap().1["b"], "x=y z");
    let body = "{\"a\": 123456789012345678901234567890}";
    slack.ok(&["api", "test.numbers", "--body", body]);
    assert_eq!(slack.state().calls.last().unwrap().1["json"], body);
    assert_eq!(slack.run(&["api", "test.numbers", "--body", "[1]"]).0, 2);
    let (code, out, _) = slack.run(&["api", "no.such"]);
    assert_eq!((code, out.as_str()), (1, "{\"error\":\"unknown_method\",\"ok\":false}\n"));
    slack.fault("test.numbers", Fault::Status(500));
    assert_eq!(slack.run(&["api", "test.numbers"]).0, 3);
    assert_eq!(slack.state().count("test.numbers"), 3);
}

#[test]
fn tokens_never_leave_the_token_file() {
    let slack = general(0);
    let secret = token();
    let leak = |name: &str| Fault::Reply(json!({"ok": false, "error": name, "needed": token()}).to_string());
    {
        let mut s = slack.state();
        let at = s.add(GENERAL, 1, ME, &format!("my token is {secret}"));
        s.get(GENERAL, &at).unwrap()["files"] = json!([{"id": "F1", "name": secret, "size": 1}]);
        s.users[0] = user(ME, &secret);
        s.channels[1]["name"] = secret.clone().into();
    }
    let mut seen = String::new();
    let mut run = |args: &[&str]| {
        let (_, out, err) = slack.run(args);
        seen.push_str(&out);
        seen.push_str(&err);
    };
    run(&["read", "general"]);
    run(&["read", "general", "--json"]);
    run(&["find", "general"]);
    run(&["find", "xox"]);
    run(&["search", "token"]);
    for n in 2..5 {
        slack.state().add(GENERAL, n, ME, &secret);
    }
    run(&["search", &secret, "-n", "1"]);
    run(&["search", &secret, "-n", "1", "--json"]);
    let escaped = secret.replacen('x', "\\u0078", 1);
    slack.fault("test.numbers", Fault::Reply(format!("{{\"ok\":true,\"t\":\"{escaped}\"}}")));
    run(&["api", "test.numbers"]);
    run(&["auth", &secret]);
    run(&["auth", "--check"]);
    run(&["read", &secret]);
    run(&["post", &secret, &secret]);
    run(&["--", &secret]);
    run(&[&format!("--{secret}")]);
    run(&["api", "test.numbers", &format!("--{secret}")]);
    run(&["-w", &secret, "read", "general"]);
    slack.fault("test.numbers", leak(&secret));
    run(&["api", "test.numbers"]);
    slack.fault("chat.postMessage", leak(&secret));
    run(&["post", GENERAL, "x"]);
    slack.fault("chat.postMessage", leak("missing_scope"));
    run(&["post", GENERAL, "x"]);
    assert!(seen.contains("[masked]"));
    assert!(seen.contains("more: search [masked]"), "{seen}");
    assert!(!seen.contains(&secret) && !seen.contains(&escaped), "{seen}");
    assert!(!slack.saved().contains(&secret));
}

#[test]
fn auth_checks_before_saving() {
    let slack = Slack::start();
    let tokens = slack.home.join(".config/slka/tokens");
    let before = std::fs::read_to_string(&tokens).unwrap();
    let bot = format!("xox{}-1234567890-abcdef", "b");
    assert_eq!(slack.run_with(&["auth"], Some(&bot)).status.code(), Some(1));
    slack.fault("auth.test", Fault::Reply("{\"ok\":false,\"error\":\"invalid_auth\"}".into()));
    assert_eq!(slack.run_with(&["auth"], Some(&token())).status.code(), Some(1));
    assert_eq!(std::fs::read_to_string(&tokens).unwrap(), before);
    slack.state().scopes = "channels:read,chat:write".into();
    let (code, _, err) = slack.run(&["auth"]);
    assert!(code == 1 && err.contains("manifest_json=") && err.contains("in their own terminal"), "{err}");
    let done = slack.run_with(&["auth"], Some(&token()));
    let out = String::from_utf8(done.stdout).unwrap();
    assert!(out.starts_with("ok: sato @ Acme Inc (default workspace)\nnote: the token lacks"), "{out}");
    assert!(out.contains("reactions:write") && !out.contains(" chat:write"));
    slack.ok(&["auth", "--remove"]);
    let (code, _, err) = slack.run(&["read", "general"]);
    assert_eq!((code, err.as_str()), (1, "err auth: no token yet. Run: slka auth\n"));
}

#[test]
fn substitution_keeps_the_rest_of_the_structure() {
    let slack = general(0);
    let blocks = json!([
        {"type": "header", "block_id": "h", "text": {"type": "plain_text", "text": "予定", "emoji": true}},
        {"type": "divider", "block_id": "d"},
        {"type": "rich_text", "block_id": "r", "elements": [
            {"type": "rich_text_section", "elements": [
                {"type": "text", "text": "10 時", "style": {"bold": true}}, {"type": "user", "user_id": TANAKA},
                {"type": "text", "text": "ls -la", "style": {"code": true}}]},
            {"type": "rich_text_list", "style": "ordered", "indent": 1, "border": 0, "elements": [
                {"type": "rich_text_section", "elements": [{"type": "text", "text": "確認"}]}]}]}]);
    slack.state().add(GENERAL, 1, ME, "x");
    slack.state().get(GENERAL, &ts(1)).unwrap()["blocks"] = blocks.clone();
    let handle = slack.handle(&["read", "general"], "予定");
    slack.ok(&["edit", &handle, "--sub", "10 時", "11 時"]);
    let mut expected = blocks;
    expected[2]["elements"][0]["elements"][0]["text"] = "11 時".into();
    assert_eq!(slack.state().get(GENERAL, &ts(1)).unwrap()["blocks"], expected);
    assert_ne!(expected, rich("x"));
}

/// A limit on the size of files stops a write halfway, like a full disk.
#[test]
fn a_write_that_stops_halfway_loses_nothing() {
    let slack = general(60);
    let limited = |args: &[&str]| {
        let mut command = std::process::Command::new("/bin/sh");
        command.args(["-c", "trap '' XFSZ; ulimit -f 4; exec \"$0\" \"$@\"", env!("CARGO_BIN_EXE_slka")]);
        command.args(args).env_clear().env("HOME", &slack.home).env("SLKA_TEST_URL", &slack.url);
        let done = command.stdin(Stdio::null()).output().unwrap();
        (done.status.code(), String::from_utf8(done.stdout).unwrap())
    };
    let (code, out) = limited(&["read", "general", "-n", "60"]);
    assert_eq!((code, out.matches(&format!("{GENERAL}:17")).count()), (Some(0), 60), "{out}");
    let (code, out) = limited(&["post", "general", "from a full disk"]);
    assert_eq!((code, out.contains(&format!("ok {GENERAL}:"))), (Some(0), true), "{out}");
    assert_eq!(slack.state().count("chat.postMessage"), 1);
    // With space again, everything gets a handle, and every handle is right.
    let out = slack.ok(&["read", "general", "-n", "60"]);
    for line in out.lines().filter(|l| l.contains("message ")) {
        let (handle, text) = (line.split(' ').next().unwrap(), line.split_once(": ").unwrap().1);
        assert_eq!(words(handle), 3, "{line}");
        assert!(slack.ok(&["read", handle, "-n", "1"]).contains(text));
    }
}

/// Not a test: the Slack that bench/run.py uses. It reads the workspace as one line
/// of JSON, serves it until standard input closes, and prints what is left.
#[test]
#[ignore = "a server for bench/run.py"]
fn serve() {
    let slack = Slack::start();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    let mut setup: serde_json::Value = serde_json::from_str(&line).unwrap();
    {
        let mut s = slack.state();
        s.lenient = true;
        s.users = serde_json::from_value(setup["users"].take()).unwrap();
        s.channels = serde_json::from_value(setup["channels"].take()).unwrap();
        s.messages = serde_json::from_value(setup["messages"].take()).unwrap();
        if let [channel, ts, seen, text] =
            ["channel", "ts", "seen", "text"].map(|k| setup["change"][k].as_str())
            && let (Some(channel), Some(ts), Some(seen), Some(text)) = (channel, ts, seen, text)
        {
            let (channel, ts, text) = (channel.to_string(), ts.to_string(), text.to_string());
            s.after.push((seen.to_string(), Box::new(move |s| s.set_text(&channel, &ts, &text))));
        }
    }
    let slka = env!("CARGO_BIN_EXE_slka");
    println!("\n@{}", json!({"url": slack.url, "home": slack.home, "slka": slka}));
    std::io::read_to_string(std::io::stdin()).unwrap();
    let s = slack.state();
    println!(
        "\n@{}",
        json!({"messages": s.messages, "calls": s.calls, "change_is_pending": !s.after.is_empty()})
    );
}

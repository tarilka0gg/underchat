//! `chat --cli` against a stand-in helper (tests/helper.py), over the real
//! hub: no account, nothing on any network.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// A copy of `chat` with the stand-in beside it as every network's helper,
/// and folders of its own.
struct Rig {
    dir: PathBuf,
}

impl Rig {
    fn new() -> Rig {
        static N: AtomicUsize = AtomicUsize::new(0);
        // (short: a socket's path may be 107 bytes)
        let dir = std::env::temp_dir().join(format!("uc-cli-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::create_dir_all(dir.join("cfg/underchat")).unwrap();
        for net in ["telegram", "whatsapp", "discord"] {
            let to = dir.join("bin").join(format!("uc-{net}"));
            std::fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/helper.py"), &to).unwrap();
            std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let accounts = json!([{"id":"tg","net":"telegram","name":"Me","user":"1"}, {"id":"wa","net":"whatsapp","name":"Me","user":"1"},
            {"id":"dc","net":"discord","name":"Me","user":"1"}, {"id":"out","net":"telegram","name":"Out","user":"2"}]);
        std::fs::write(dir.join("cfg/underchat/accounts.json"), accounts.to_string()).unwrap();
        std::fs::copy(env!("CARGO_BIN_EXE_chat"), dir.join("bin/chat")).unwrap();
        // a process another test starts right now has the copy open for writing
        // for a moment, and until then it can't be run
        while let Err(e) = Command::new(dir.join("bin/chat")).args(["--cli", "help"]).output() {
            assert_eq!(e.kind(), std::io::ErrorKind::ExecutableFileBusy, "{e}");
            std::thread::sleep(Duration::from_millis(5));
        }
        Rig { dir }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(self.dir.join("bin/chat"));
        c.arg("--cli").args(args).env("XDG_CONFIG_HOME", self.dir.join("cfg")).env("XDG_DATA_HOME", self.dir.join("data")).env("TZ", "UTC");
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).stdin(Stdio::null()).output().unwrap()
    }

    /// Its lines, when it went well.
    fn lines(&self, args: &[&str]) -> Vec<String> {
        let o = self.run(args);
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap().lines().map(str::to_string).collect()
    }

    fn json(&self, args: &[&str]) -> Vec<Value> {
        self.lines(args).iter().map(|l| serde_json::from_str(l).unwrap()).collect()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        // the hub and its helpers leave by themselves in a few seconds
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn ids(v: &[Value]) -> Vec<&str> {
    v.iter().map(|m| m["id"].as_str().unwrap()).collect()
}

#[test]
fn accounts_and_chats() {
    let r = Rig::new();
    assert_eq!(r.lines(&["accounts"])[1], "wa\twhatsapp\tMe");
    assert_eq!(r.json(&["accounts", "--json"])[2]["net"], "discord");
    // at the same time: each waits a moment for a list that is still coming
    std::thread::scope(|t| {
        for net in ["tg", "wa", "dc"] {
            let r = &r;
            t.spawn(move || {
                // by order; one that isn't in the list (order 0) is left out
                let all = ["5\t2\t12-20 03:01\tAnn\tline one ↵ line two", "-100\t0\t12-20 03:00\tРобота\thi"];
                assert_eq!(r.lines(&["chats", net]), all, "{net}");
            });
        }
        t.spawn(|| assert_eq!(r.lines(&["chats", "tg", "--limit", "1"]).len(), 1));
        t.spawn(|| assert_eq!(r.json(&["chats", "tg", "--json"])[0]["last"]["text"], "line one\nline two"));
        t.spawn(|| assert_eq!(r.json(&["find", "tg", "РОБ", "--json"])[0]["id"], "-100"));
        t.spawn(|| assert_eq!(r.lines(&["find", "tg", "old"])[0].split('\t').next(), Some("77")));
        t.spawn(|| assert!(r.lines(&["find", "tg", "nobody"]).is_empty()));
        t.spawn(|| assert!(r.lines(&["find", "tg", "left it"]).is_empty()));
    });
}

#[test]
fn history_in_pages() {
    let r = Rig::new();
    for net in ["tg", "wa", "dc"] {
        // the stand-in has messages 1 to 250 a minute apart, newest first
        let h = r.json(&["history", net, "5", "--limit", "230", "--json"]);
        let want: Vec<String> = (21..=250).map(|i| i.to_string()).collect();
        assert_eq!(ids(&h), want, "{net}");
        assert!(h[0].get("for").is_none());
    }
    assert_eq!(r.lines(&["history", "tg", "5"]).len(), 30);
    assert_eq!(ids(&r.json(&["history", "tg", "5", "--limit", "2", "--before", "100", "--json"])), ["98", "99"]);
    // all of them there are, and no more
    assert_eq!(r.lines(&["history", "tg", "5", "--limit", "999"]).len(), 250);
    let since = (1_766_200_000 + 120 * 60).to_string();
    assert_eq!(ids(&r.json(&["history", "tg", "5", "--since", &since, "--json"])).first(), Some(&"120"));
    let last = r.lines(&["history", "tg", "5", "--limit", "3"]);
    assert_eq!(last[0], "[12-20 07:14] Ann: [photo] look here </pics/248.jpg>");
    assert_eq!(last[1], "[12-20 07:15] Ann: [voice]");
    assert_eq!(last[2], "[12-20 07:16] me: number 250");
}

#[test]
fn searching() {
    let r = Rig::new();
    for net in ["tg", "wa", "dc"] {
        let o = r.run(&["search", net, "5", "NUMBER 24", "--json"]);
        let found: Vec<Value> = String::from_utf8_lossy(&o.stdout).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(ids(&found), ["24", "240", "241", "242", "243", "244", "245", "246", "247"], "{net}: {}", err(&o));
        // what was not looked at is said
        assert_eq!(err(&o).is_empty(), net == "tg", "{net}: {}", err(&o));
    }
    assert_eq!(ids(&r.json(&["search", "tg", "5", "number", "--limit", "2", "--json"])), ["247", "250"]);
    let everywhere = r.lines(&["search", "wa", "number 250"]);
    assert_eq!(everywhere, ["[12-20 07:16] Ann (5) me: number 250"]);
    assert!(r.lines(&["search", "tg", "5", "no such words"]).is_empty());
}

#[test]
fn sending() {
    let r = Rig::new();
    for net in ["tg", "wa", "dc"] {
        assert_eq!(r.lines(&["send", net, "5", "hello"]), ["sent 1001"], "{net}");
    }
    let mut c = r.command(&["send", "tg", "5", "-", "--json"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    c.stdin.take().unwrap().write_all("два\nрядки\n".as_bytes()).unwrap();
    let o = c.wait_with_output().unwrap();
    let m: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!((m["text"].as_str(), m["mine"].as_bool()), (Some("два\nрядки"), Some(true)));

    // refused: why, and no success
    let o = r.run(&["send", "tg", "5", "refuse this"]);
    assert_eq!((o.status.code(), o.stdout.len()), (Some(1), 0));
    assert_eq!(err(&o), "chat: message not sent: CHAT_WRITE_FORBIDDEN\n");
    assert_eq!(r.run(&["send", "tg", "5", ""]).status.code(), Some(1));
    assert_eq!(r.run(&["send", "tg", "5", "two", "words"]).status.code(), Some(2));
}

#[test]
fn what_can_go_wrong() {
    let r = Rig::new();
    assert!(err(&r.run(&["chats", "nobody"])).contains("no account nobody"));
    assert!(err(&r.run(&["chats", "out"])).contains("not signed in"));
    assert!(err(&r.run(&["history", "tg", "404"])).contains("Chat not found"));
    assert!(err(&r.run(&["history", "wa", "123"])).contains("no chat 123"));
    assert_eq!(r.run(&["dance"]).status.code(), Some(2));
    assert_eq!(r.run(&[]).status.code(), Some(2));
    assert!(r.run(&["--help"]).status.success());
}

/// With a window open: the same helper answers, and the window sees what is
/// sent but nothing of what a script reads.
#[test]
fn beside_an_open_window() {
    let r = Rig::new();
    r.lines(&["chats", "tg"]); // starts the hub
    let mut window = UnixStream::connect(r.dir.join("data/underchat/hub.sock")).unwrap();
    window.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    writeln!(window, "{}", json!({"op":"start","account":"tg","net":"telegram","dir":r.dir.join("data/underchat/telegram/tg"),"start":{"cmd":"start"}}))
        .unwrap();
    r.lines(&["history", "tg", "5"]);
    r.lines(&["search", "tg", "number"]);
    assert_eq!(r.run(&["send", "tg", "5", "refuse this"]).status.code(), Some(1));
    r.lines(&["send", "tg", "5", "seen by all"]);
    let mut seen = Vec::new();
    for line in BufReader::new(window).lines() {
        let v: Value = serde_json::from_str(&line.expect("the sent message comes to the window")).unwrap();
        let done = v["ev"]["id"] == "1001"; // (its temporary one came first)
        seen.push(v["ev"].clone());
        if done {
            break;
        }
    }
    let kinds: Vec<&str> = seen.iter().filter_map(|e| e["ev"].as_str()).collect();
    assert_eq!(kinds.iter().filter(|k| **k == "message").count(), 2, "the sent one, on its way and there: {kinds:?}");
    assert!(kinds.contains(&"caught_up") && !kinds.contains(&"error") && !kinds.contains(&"history_done"), "{kinds:?}");
    let started = std::fs::read_to_string(r.dir.join("data/underchat/telegram/tg/starts")).unwrap();
    assert_eq!(started.lines().count(), 1, "one helper for all of them");
}

impl Rig {
    /// The TDLib requests made so far that change something.
    fn asked(&self) -> Vec<Value> {
        let all = std::fs::read_to_string(self.dir.join("data/underchat/telegram/tg/td")).unwrap_or_default();
        let reads =
            |v: &Value| v["@type"].as_str().is_some_and(|t| ["get", "search", "parse"].iter().any(|p| t.starts_with(p)) && t != "getCallbackQueryAnswer");
        all.lines().map(|l| serde_json::from_str(l).unwrap()).filter(|v| !reads(v)).collect()
    }

    fn policy(&self, text: &str) {
        std::fs::write(self.dir.join("cfg/underchat/agents"), text).unwrap();
    }
}

#[test]
fn polls() {
    let r = Rig::new();
    r.lines(&["poll", "tg", "-100", "Lunch?", "Pizza", "Soup", "--multi", "--public", "--for", "1h"]);
    r.lines(&["poll", "tg", "-100", "2+2?", "3", "4", "--quiz", "2", "--explain", "maths"]);
    r.lines(&["vote", "tg", "-100", "#7", "1", "2"]);
    r.lines(&["vote", "tg", "-100", "#7", "none"]);
    r.lines(&["close-poll", "tg", "-100", "#7"]);
    let q = r.asked();
    let c = &q[0]["input_message_content"];
    assert_eq!((&c["is_anonymous"], &c["allows_multiple_answers"], &c["options"][1]["text"]["text"]), (&json!(false), &json!(true), &json!("Soup")));
    assert_eq!(q[1]["input_message_content"]["type"]["correct_option_ids"], json!([1]));
    assert_eq!((&q[2]["option_ids"], &q[2]["message_id"], &q[3]["option_ids"]), (&json!([0, 1]), &json!(7 * 1_048_576), &json!([])));
    assert_eq!(q[4]["@type"], "stopPoll");
    let v = r.lines(&["votes", "tg", "-100", "#7", "--voters"]);
    assert_eq!(v[..4], ["Lunch? (4 votes)", "1. Pizza: 2 (50%) ← your vote", "   11 Ivan", "   12 Spammer"]);
    assert_eq!(r.run(&["poll", "tg", "-100", "one?", "a", "b", "--quiz", "3"]).status.code(), Some(2));
}

#[test]
fn running_a_group() {
    let r = Rig::new();
    let who = r.lines(&["members", "tg", "-100"]);
    assert_eq!(who[..4], ["10\tOlena\towner", "11\tIvan\tadmin", "12\tSpammer", "13\tGone\tbanned"]);
    // by name, by id, and as who wrote a message
    r.lines(&["mute", "tg", "-100", "spammer", "--for", "2h"]);
    r.lines(&["ban", "tg", "-100", "#7", "--purge"]);
    r.lines(&["kick", "tg", "-100", "12"]);
    r.lines(&["unban", "tg", "-100", "13"]);
    r.lines(&["unmute", "tg", "-100", "14"]);
    r.lines(&["promote", "tg", "-100", "12", "--rights", "pin_messages"]);
    r.lines(&["demote", "tg", "-100", "11"]);
    let q = r.asked();
    let kinds: Vec<&str> = q.iter().map(|v| v["status"]["@type"].as_str().unwrap_or("ban").trim_start_matches("chatMemberStatus")).collect();
    assert_eq!(kinds, ["Restricted", "ban", "Left", "Left", "Member", "Administrator", "Member"]);
    assert_eq!((&q[0]["status"]["permissions"]["can_send_basic_messages"], &q[0]["status"]["is_member"]), (&json!(false), &json!(true)));
    assert_eq!((&q[1]["revoke_messages"], &q[1]["banned_until_date"], &q[1]["member_id"]["user_id"]), (&json!(true), &json!(0), &json!(12)));
    assert_eq!((&q[5]["status"]["rights"]["can_pin_messages"], &q[5]["status"]["rights"]["can_delete_messages"]), (&json!(true), &json!(false)));
    // what would do something else than it says is not done
    for (args, code) in [
        (&["mute", "tg", "-100", "11"][..], 1),
        (&["ban", "tg", "-100", "10"], 1),
        (&["kick", "tg", "-100", "nobody"], 1),
        (&["mute", "tg", "-100", "12", "--for", "10s"], 2),
        (&["unban", "tg", "-100", "12"], 0),
        (&["unmute", "tg", "-100", "12"], 0),
        (&["set", "tg", "-100", "slowmode", "7s"], 2),
        (&["td", "tg", "deleteChat", "{}"], 1),
        (&["td-do", "tg", "logOut"], 1),
        (&["kick", "wa", "5", "12"], 1),
    ] {
        assert_eq!(r.run(args).status.code(), Some(code), "{args:?}");
    }
    assert_eq!(r.asked().len(), 7);
    assert_eq!(r.lines(&["permissions", "tg", "-100", "-photos"])[0], "may: send_basic_messages");
    assert_eq!(r.asked()[7]["permissions"]["can_send_photos"], false);
}

#[test]
fn bots_and_sending_in_other_ways() {
    let r = Rig::new();
    assert_eq!(r.lines(&["buttons", "tg", "5", "#7"]), ["1. Yes", "2. Pay Buy"]);
    // (a code is hidden in whatever comes back)
    let o = r.lines(&["press", "tg", "5", "#7", "Yes"]);
    assert_eq!(o, ["pressed: Thanks! Your code: •••"]);
    assert_eq!(r.asked()[0]["payload"]["data"], "eWVz");
    assert!(err(&r.run(&["press", "tg", "5", "#7", "2"])).contains("by a person"));
    assert_eq!(r.lines(&["send", "tg", "5", "Go?", "--buttons", "Yes=yes", "--at", "+2h", "--reply", "#7"]), ["sent #1000"]);
    let q = &r.asked()[1];
    assert_eq!((&q["reply_markup"]["rows"][0][0]["type"]["data"], &q["reply_to"]["message_id"]), (&json!("eWVz"), &json!(7 * 1_048_576)));
    assert!(q["options"]["scheduling_state"]["send_date"].as_i64().unwrap() > 1_766_200_000);
}

#[test]
fn what_the_user_allows() {
    let r = Rig::new();
    r.policy("allow = read\naccounts = tg\nhide_chats = -100\n");
    assert_eq!(r.lines(&["accounts"]).len(), 1);
    assert_eq!(r.lines(&["chats", "tg"]).len(), 1);
    for (args, why) in [
        (&["send", "tg", "5", "hi"][..], "not in the allow line"),
        (&["history", "tg", "-100"], "keeps"),
        (&["history", "tg", "-100:4"], "keeps"),
        (&["chats", "wa"], "no account wa"),
        (&["td", "tg", "getChat", "{\"chat_id\":-100}"], "keeps some chats"),
    ] {
        let o = r.run(args);
        assert!(o.status.code() == Some(1) && err(&o).contains(why), "{args:?}: {}", err(&o));
    }
    // a mistake in it lets nothing through
    r.policy("alow = read\n");
    assert_eq!(r.run(&["chats", "tg"]).status.code(), Some(1));
    std::fs::remove_file(r.dir.join("cfg/underchat/agents")).unwrap();
    assert!(err(&r.run(&["send", "tg", "5", "x", "--file", "/etc/hostname"])).contains("\"files\""));
    assert!(r.lines(&["td", "tg", "getUser", "{\"user_id\":12}"])[0].contains("\"phone_number\":\"hidden\""));
}

#[test]
fn short_answers() {
    let r = Rig::new();
    let h = r.lines(&["history", "tg", "5", "--limit", "4", "--compact"]);
    assert_eq!(
        h,
        ["2025-12-20", "07:13 Ann 247: number 247", "07:14 248: [photo] look here </pics/248.jpg>", "07:15 249: [voice]", "07:16 me 250: number 250"]
    );
    assert_eq!(r.lines(&["history", "tg", "5", "--limit", "1", "--compact", "--brief", "3"])[1], "07:16 me 250: num…(+7)");
    assert_eq!(r.lines(&["history", "tg", "5", "--limit", "1", "--fields", "id,text"]), ["{\"id\":\"250\",\"text\":\"number 250\"}"]);
}

#[test]
fn over_mcp() {
    let r = Rig::new();
    r.policy("allow = read, send\n");
    let mut c = Command::new(r.dir.join("bin/chat"));
    c.arg("--mcp").env("XDG_CONFIG_HOME", r.dir.join("cfg")).env("XDG_DATA_HOME", r.dir.join("data")).env("TZ", "UTC");
    let mut child = c.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let (mut to, mut from) = (child.stdin.take().unwrap(), BufReader::new(child.stdout.take().unwrap()));
    let mut id = 0;
    let mut ask = |method: &str, params: Value| -> Value {
        id += 1;
        writeln!(to, "{}", json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})).unwrap();
        let mut l = String::new();
        from.read_line(&mut l).unwrap();
        let v: Value = serde_json::from_str(&l).unwrap();
        assert_eq!(v["id"], id);
        v
    };
    assert_eq!(ask("initialize", json!({"protocolVersion":"2025-06-18"}))["result"]["serverInfo"]["name"], "underchat");
    let tools = ask("tools/list", json!({}));
    let names: Vec<&str> = tools["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["chat_read", "chat_send"]);
    let mut call = |tool: &str, args: &[&str]| {
        let v = ask("tools/call", json!({"name": tool, "arguments": {"args": args}}));
        (v["result"]["content"][0]["text"].as_str().unwrap().to_string(), v["result"]["isError"] == true)
    };
    assert_eq!(call("chat_read", &["history", "tg", "5", "--limit", "1"]), ("2025-12-20\n07:16 me 250: number 250".into(), false));
    // reading must not be a way to send
    assert!(call("chat_read", &["send", "tg", "5", "hi"]).1);
    assert!(call("chat_admin", &["kick", "tg", "-100", "12"]).1);
    assert_eq!(call("chat_send", &["send", "tg", "5", "hi"]), ("sent 1001".into(), false));
    // the session stays: the next ones are quick
    let t = std::time::Instant::now();
    for _ in 0..20 {
        assert!(!call("chat_read", &["history", "tg", "5"]).1);
    }
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    assert_eq!(std::fs::read_to_string(r.dir.join("data/underchat/telegram/tg/starts")).unwrap().lines().count(), 1);
    drop(to);
    assert!(child.wait().unwrap().success());
}

/// `chat --mcp`, asked over its pipes.
struct Agent {
    child: std::process::Child,
    from: BufReader<std::process::ChildStdout>,
}

impl Agent {
    fn new(r: &Rig, more: &[&str]) -> Agent {
        let mut c = Command::new(r.dir.join("bin/chat"));
        c.arg("--mcp").args(more).env("XDG_CONFIG_HOME", r.dir.join("cfg")).env("XDG_DATA_HOME", r.dir.join("data")).env("TZ", "UTC");
        let mut child = c.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let from = BufReader::new(child.stdout.take().unwrap());
        Agent { child, from }
    }

    fn next(&mut self) -> Value {
        let mut l = String::new();
        self.from.read_line(&mut l).unwrap();
        serde_json::from_str(&l).unwrap()
    }

    fn ask(&mut self, method: &str, params: Value) {
        writeln!(self.child.stdin.as_mut().unwrap(), "{}", json!({"jsonrpc":"2.0","id":1,"method":method,"params":params})).unwrap();
    }

    fn call(&mut self, args: &[&str]) -> String {
        let tool = if args[0] == "send" { "chat_send" } else { "chat_read" };
        self.ask("tools/call", json!({"name": tool, "arguments": {"args": args}}));
        self.next()["result"]["content"][0]["text"].as_str().unwrap().to_string()
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn an_agent_is_told_of_the_chats_it_follows() {
    let r = Rig::new();
    let mut a = Agent::new(&r, &[]);
    assert!(a.call(&["follow", "tg", "5"]).starts_with("following 5"));
    // (they come with whichever answer is next)
    let poke = |a: &mut Agent, chat: &str, n: &str| {
        let sent = a.call(&["send", "tg", chat, &format!("poke {n}")]);
        std::thread::sleep(Duration::from_millis(300));
        sent + &a.call(&["accounts"])
    };
    let told = poke(&mut a, "5", "300");
    assert!(told.contains("Ann (5) Ann 300: poked 300") && !told.contains("301"), "{told}");
    // once
    assert!(!a.call(&["accounts"]).contains("poked"));
    // what watch gives isn't told again
    let sent = a.call(&["send", "tg", "5", "poke 310"]);
    let seen = a.call(&["watch", "tg", "5", "--seconds", "5"]);
    let later = a.call(&["accounts"]);
    assert!(!later.contains("poked"), "{later}");
    assert!(sent.contains("poked 310") || seen.contains("poked 310"), "{sent} | {seen}");
    // the hub went away (an install): it goes on with the new one
    let hub = std::fs::read_dir("/proc").unwrap().flatten().find(|p| {
        std::fs::read_link(p.path().join("exe")).is_ok_and(|e| e == r.dir.join("bin/chat"))
            && std::fs::read(p.path().join("cmdline")).is_ok_and(|c| c.ends_with(b"--hub\0"))
    });
    Command::new("kill").arg(hub.unwrap().file_name()).status().unwrap();
    std::thread::sleep(Duration::from_secs(1));
    let told = poke(&mut a, "5", "320");
    assert!(told.contains("poked 320"), "{told}");
    // hidden or not followed any more: nothing
    r.policy("hide_chats = 5\n");
    assert!(!poke(&mut a, "-100", "330").contains("poked"));
    r.policy("");
    a.call(&["unfollow", "tg"]);
    assert!(!poke(&mut a, "5", "340").contains("poked"));
}

#[test]
fn followed_messages_are_pushed() {
    let r = Rig::new();
    let mut a = Agent::new(&r, &["--push"]);
    a.ask("initialize", json!({}));
    assert!(a.next()["result"]["capabilities"]["experimental"]["claude/channel"].is_object());
    a.call(&["follow", "tg", "5"]);
    r.lines(&["send", "tg", "5", "poke 400"]);
    let m = a.next();
    assert_eq!((m["method"].as_str(), m["params"]["meta"]["messages"].as_str()), (Some("notifications/claude/channel"), Some("1")), "{m}");
    assert!(m["params"]["content"].as_str().unwrap().contains("poked 400") && m.get("id").is_none());
}

#[test]
fn watching_from_a_message_on() {
    let r = Rig::new();
    // 250 is ours
    assert_eq!(ids(&r.json(&["watch", "tg", "5", "--after", "246", "--json"])), ["247", "248", "249"]);
    let t = std::time::Instant::now();
    assert!(r.lines(&["watch", "tg", "5", "--after", "249", "--seconds", "1"]).is_empty() && t.elapsed() >= Duration::from_secs(1));
    assert!(err(&r.run(&["watch", "tg", "5", "--after", "9"])).contains("history --since"));
    assert_eq!(r.run(&["watch", "tg", "--after", "9"]).status.code(), Some(2));
    assert_eq!(r.run(&["follow", "tg", "5"]).status.code(), Some(2));
}

//! What only Telegram has: polls, running groups and channels, bots, and
//! everything else as plain TDLib requests.

use super::policy::Perm;
use super::session::Session;
use super::{Args, Ctx, Page, Res, failed, msg_id, one_line, short, str_of, time, usage};
use serde_json::{Map, Value, json};

/// A group's kinds of writing, as `chatPermissions` calls them without can_.
const WRITING: &[&str] = &[
    "send_basic_messages",
    "send_audios",
    "send_documents",
    "send_photos",
    "send_videos",
    "send_video_notes",
    "send_voice_notes",
    "send_polls",
    "send_other_messages",
    "add_link_previews",
    "react_to_messages",
];
const OTHER: &[&str] = &["edit_tag", "change_info", "invite_users", "pin_messages", "create_topics"];
/// Admin rights without can_, and the ones `promote` gives by itself.
const RIGHTS: &[&str] = &[
    "manage_chat",
    "change_info",
    "post_messages",
    "edit_messages",
    "delete_messages",
    "invite_users",
    "restrict_members",
    "pin_messages",
    "manage_topics",
    "promote_members",
    "manage_video_chats",
    "post_stories",
    "edit_stories",
    "delete_stories",
    "manage_direct_messages",
    "manage_tags",
    "send_welcome_messages",
];
const GROUP_ADMIN: &[&str] = &["manage_chat", "delete_messages", "invite_users", "restrict_members", "pin_messages", "manage_topics", "manage_video_chats"];
const CHANNEL_ADMIN: &[&str] = &["manage_chat", "post_messages", "edit_messages", "delete_messages", "invite_users"];

/// TDLib requests no script gets to make: signing in and out, passwords and
/// sessions, money, passports, calls, and the program's own settings.
const NEVER: &[&str] = &[
    "Authentication",
    "logOut",
    "close",
    "destroy",
    "deleteAccount",
    "AccountTtl",
    "Password",
    "Passkey",
    "Recovery",
    "EmailAddress",
    "QrCode",
    "PhoneNumber",
    "terminate",
    "Session",
    "Ownership",
    "OwnerAfter",
    "Privacy",
    "Token",
    "Passport",
    "Oauth",
    "LoginUrl",
    "WebApp",
    "ExternalLink",
    "ConnectedWebsite",
    "Prox",
    "Option",
    "Tdlib",
    "Database",
    "Storage",
    "Log",
    "Payment",
    "Order",
    "Gift",
    "Stars",
    "StarA",
    "StarC",
    "StarG",
    "StarP",
    "StarR",
    "StarS",
    "StarT",
    "StarW",
    "Gram",
    "Ton",
    "OnRamp",
    "Revenue",
    "Premium",
    "BankCard",
    "AffiliateProgram",
    "Paid",
    "PushReceiver",
    "registerDevice",
    "Rtmp",
    "importContacts",
    "createCall",
    "acceptCall",
    "GroupCall",
    "joinVideoChat",
    "sendCall",
    "discardCall",
    "Business",
    "test",
    "StakeDice",
    "Boost",
    "UserSupport",
    "getUserLink",
];
/// They read by name, but do something: `press`, `inline` do them.
const ACTS: &[&str] = &["getCallbackQueryAnswer", "getInlineQueryResults", "getWidgetQueryAnswer", "getBotProfileWidgetQueryAnswer"];

/// A chat's TDLib id, and the topic when it is one.
fn place(chat: &str) -> Res<(i64, Option<i64>)> {
    let (c, t) = chat.split_once(':').map_or((chat, None), |(c, t)| (c, Some(t)));
    match (c.parse(), t.map(str::parse).transpose()) {
        (Ok(c), Ok(t)) => Ok((c, t)),
        _ => failed(format!("{chat} is no Telegram chat")),
    }
}

/// The chat a public name leads to.
pub fn public_chat(s: &mut Session, name: &str) -> Res<i64> {
    let c = s.td("searchPublicChat", json!({ "username": name }))?;
    c["id"].as_i64().map_or_else(|| failed(format!("nobody is called @{name}")), Ok)
}

/// Is there such a chat? (Asked only about one the list doesn't have.)
pub fn exists(s: &mut Session, chat: i64) -> bool {
    s.td("getChat", json!({ "chat_id": chat })).is_ok()
}

fn number(s: &Session, w: &str) -> Res<i64> {
    msg_id(s, w)?.parse().map_or_else(|_| usage(format!("{w} is no message id")), Ok)
}

fn list<'a>(v: &'a Value, k: &str) -> &'a [Value] {
    v[k].as_array().map_or(&[], Vec::as_slice)
}

/// An int64 is text in TDLib's JSON, an int53 a number.
fn int(v: &Value) -> i64 {
    v.as_i64().or_else(|| v.as_str()?.parse().ok()).unwrap_or(0)
}

fn sender(id: i64) -> Value {
    if id > 0 { json!({ "@type": "messageSenderUser", "user_id": id }) } else { json!({ "@type": "messageSenderChat", "chat_id": id }) }
}

fn sender_id(v: &Value) -> i64 {
    v["user_id"].as_i64().or_else(|| v["chat_id"].as_i64()).unwrap_or(0)
}

fn name(s: &mut Session, id: i64) -> String {
    if let Some(n) = s.names.get(&id) {
        return n.clone();
    }
    let n = if id > 0 {
        s.td("getUser", json!({ "user_id": id })).map_or(String::new(), |u| {
            let full = format!("{} {}", str_of(&u, "first_name"), str_of(&u, "last_name")).trim().to_string();
            username(&u).map_or(full.clone(), |n| format!("{full} @{n}"))
        })
    } else {
        s.td("getChat", json!({ "chat_id": id })).map_or(String::new(), |c| str_of(&c, "title").to_string())
    };
    if !n.is_empty() {
        s.names.insert(id, n.clone());
    }
    n
}

fn username(v: &Value) -> Option<&str> {
    v["usernames"]["active_usernames"][0].as_str()
}

/// Who is meant: an id, @name, #N (who wrote that message), or a member's
/// exact name.
fn user(s: &mut Session, chat: i64, w: &str) -> Res<i64> {
    if let Some(n) = w.strip_prefix('@') {
        return public_chat(s, n);
    }
    if w.starts_with('#') {
        let id = number(s, w)?;
        let m = s.td("getMessage", json!({ "chat_id": chat, "message_id": id }))?;
        return Ok(sender_id(&m["sender_id"]));
    }
    if let Ok(id) = w.parse::<i64>()
        && id != 0
    {
        return Ok(id);
    }
    let found = s.td("searchChatMembers", json!({ "chat_id": chat, "query": w, "limit": 50 }))?;
    let ids: Vec<i64> = list(&found, "members").iter().map(|m| sender_id(&m["member_id"])).collect();
    let mut fit = Vec::new();
    for id in ids {
        let n = name(s, id);
        if n.split(" @").next().unwrap_or("").eq_ignore_ascii_case(w) || n.split(" @").next().unwrap_or("").to_lowercase() == w.to_lowercase() {
            fit.push(id);
        }
    }
    match fit[..] {
        [id] => Ok(id),
        [] => failed(format!("no member is called {w} (members looks for a part of a name)")),
        _ => failed(format!("{} members are called {w}: use the id", fit.len())),
    }
}

fn supergroup(s: &mut Session, chat: i64) -> Res<i64> {
    let c = s.td("getChat", json!({ "chat_id": chat }))?;
    c["type"]["supergroup_id"].as_i64().map_or_else(|| failed("that works in supergroups and channels only"), Ok)
}

fn text_of(s: &mut Session, text: &str) -> Res<Value> {
    s.td("parseMarkdown", json!({ "text": { "@type": "formattedText", "text": text } }))
}

/// `--for`, as the time it ends. Telegram takes under 30 s and over 366 days
/// for ever, so those are refused.
fn until(a: &Args) -> Res<i64> {
    match a.get("for").map(super::time::length).transpose()? {
        None => Ok(0),
        Some(n) if (60..=366 * 86400).contains(&n) => Ok(super::time::now() + n),
        Some(_) => usage("--for goes from 1m to 366d (leave it out for ever)"),
    }
}

fn kind(status: &Value) -> &str {
    str_of(status, "@type").strip_prefix("chatMemberStatus").unwrap_or("")
}

fn role(status: &Value) -> String {
    let end = |k: &str| match status[k].as_i64().unwrap_or(0) {
        0 => String::new(),
        t => format!(" until {}", super::time::when(t)),
    };
    match kind(status) {
        "Creator" => "owner".into(),
        "Administrator" => "admin".into(),
        "Restricted" if status["permissions"]["can_send_basic_messages"] == true => format!("restricted{}", end("restricted_until_date")),
        "Restricted" => format!("muted{}", end("restricted_until_date")),
        "Banned" => format!("banned{}", end("banned_until_date")),
        "Left" => "not there".into(),
        _ => "member".into(),
    }
}

fn status(s: &mut Session, chat: i64, who: i64) -> Res<Value> {
    Ok(s.td("getChatMember", json!({ "chat_id": chat, "member_id": sender(who) }))?["status"].take())
}

fn set_status(s: &mut Session, chat: i64, who: i64, status: Value) -> Res<()> {
    s.td("setChatMemberStatus", json!({ "chat_id": chat, "member_id": sender(who), "status": status })).map(drop)
}

/// `can_…` fields: those of `on` true, all others false.
fn rights(kind: &str, all: &[&[&str]], on: &[&str]) -> Value {
    let mut o = Map::new();
    o.insert("@type".into(), json!(kind));
    for r in all.iter().copied().flatten() {
        o.insert(format!("can_{r}"), json!(on.contains(r)));
    }
    Value::Object(o)
}

fn known<'a>(all: &[&'a str], w: &str) -> Res<&'a str> {
    let w = w.trim().trim_start_matches("can_");
    match all.iter().find(|r| **r == w || r.strip_prefix("send_") == Some(w)) {
        Some(r) => Ok(r),
        None => usage(format!("no permission {w}: {}", all.join(", "))),
    }
}

// ------------------------------------------------------------------ sending

const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64(b: &[u8]) -> String {
    let mut out = String::new();
    for c in b.chunks(3) {
        let n = u32::from(c[0]) << 16 | u32::from(*c.get(1).unwrap_or(&0)) << 8 | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            out.push(if i <= c.len() { DIGITS[(n >> (18 - 6 * i)) as usize & 63] as char } else { '=' });
        }
    }
    out
}

fn unbase64(s: &str) -> String {
    let (mut n, mut bits, mut out) = (0u32, 0, Vec::new());
    for d in s.bytes().filter_map(|c| DIGITS.iter().position(|d| *d == c)) {
        n = n << 6 | d as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((n >> bits) as u8);
            n &= (1 << bits) - 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `Yes=yes,No=no;Site=https://…`: rows of buttons.
fn keyboard(spec: &str) -> Res<Value> {
    let mut rows = Vec::new();
    for row in spec.split(';').filter(|r| !r.trim().is_empty()) {
        let mut buttons = Vec::new();
        for b in row.split(',') {
            let Some((text, what)) = b.split_once('=').map(|(t, w)| (t.trim(), w.trim())).filter(|(t, w)| !t.is_empty() && !w.is_empty()) else {
                return usage(format!("can't read the button {b} (Text=data or Text=https://…)"));
            };
            let link = ["https://", "http://", "tg://"].iter().any(|p| what.starts_with(p));
            if !link && what.len() > 64 {
                return usage(format!("the data of the button {text} is over 64 bytes"));
            }
            let kind = if link {
                json!({ "@type": "inlineKeyboardButtonTypeUrl", "url": what })
            } else {
                json!({ "@type": "inlineKeyboardButtonTypeCallback", "data": base64(what.as_bytes()) })
            };
            buttons.push(json!({ "@type": "inlineKeyboardButton", "text": text, "type": kind }));
        }
        rows.push(Value::Array(buttons));
    }
    if rows.is_empty() { usage("--buttons is empty") } else { Ok(json!({ "@type": "replyMarkupInlineKeyboard", "rows": rows })) }
}

/// A message with more to it than text.
fn put(s: &mut Session, chat: &str, content: Value, a: &Args) -> Res<Value> {
    let (id, topic) = place(chat)?;
    let mut o = json!({ "@type": "messageSendOptions", "disable_notification": a.on("silent") });
    if let Some(at) = a.get("at") {
        o["scheduling_state"] = json!({ "@type": "messageSchedulingStateSendAtDate", "send_date": super::time::later(at)? });
    }
    let mut p = json!({ "chat_id": id, "options": o, "input_message_content": content });
    if let Some(t) = topic {
        p["topic_id"] = json!({ "@type": "messageTopicForum", "forum_topic_id": t });
    }
    if let Some(r) = a.get("reply") {
        p["reply_to"] = json!({ "@type": "inputMessageReplyToMessage", "message_id": number(s, r)? });
    }
    if let Some(b) = a.get("buttons") {
        p["reply_markup"] = keyboard(b)?;
    }
    s.td_send("sendMessage", p)
}

pub fn send(s: &mut Session, chat: &str, text: &str, a: &Args) -> Res<Value> {
    let text = text_of(s, text)?;
    put(s, chat, json!({ "@type": "inputMessageText", "text": text }), a)
}

fn poll(s: &mut Session, chat: &str, a: &Args) -> Res<Value> {
    let plain = |t: &str| json!({ "@type": "formattedText", "text": t });
    let options = &a.words[3..];
    let kind = match a.number("quiz")? {
        None if a.get("explain").is_some() => return usage("--explain goes with --quiz"),
        None => json!({ "@type": "inputPollTypeRegular" }),
        Some(n) if n > options.len() => return usage(format!("--quiz {n}: there are {} options", options.len())),
        Some(n) => json!({ "@type": "inputPollTypeQuiz", "correct_option_ids": [n - 1], "explanation": plain(a.get("explain").unwrap_or("")) }),
    };
    let options: Vec<Value> = options.iter().map(|o| json!({ "@type": "inputPollOption", "text": plain(o) })).collect();
    let open = a.get("for").map(super::time::length).transpose()?;
    let mut content = json!({ "@type": "inputMessagePoll", "question": plain(a.word(2)), "options": options, "is_anonymous": !a.on("public"),
        "allows_multiple_answers": a.on("multi"), "allows_revoting": a.get("quiz").is_none(), "type": kind });
    if let Some(n) = open {
        content["close_date"] = json!(super::time::now() + n);
    }
    put(s, chat, content, a)
}

fn votes(ctx: &Ctx, s: &mut Session, a: &Args, chat: i64, msg: i64) -> Res<String> {
    let m = s.td("getMessage", json!({ "chat_id": chat, "message_id": msg }))?;
    let p = &m["content"]["poll"];
    if !p.is_object() {
        return failed("that message is no poll");
    }
    let options: Vec<Value> = list(p, "options")
        .iter()
        .enumerate()
        .map(|(i, o)| {
            let right = list(&p["type"], "correct_option_ids").contains(&json!(i));
            json!({ "n": i + 1, "text": o["text"]["text"], "votes": o["voter_count"], "percent": o["vote_percentage"], "mine": o["is_chosen"], "right": right })
        })
        .collect();
    let mut all = json!({ "question": p["question"]["text"], "total": p["total_voter_count"], "closed": p["is_closed"], "anonymous": p["is_anonymous"], "options": options });
    if a.on("voters") {
        if p["can_get_voters"] != true {
            return failed(if p["is_anonymous"] == true {
                "the poll is anonymous: nobody can see who voted"
            } else {
                "Telegram doesn't show who voted (vote first, or it has no votes)"
            });
        }
        let limit = a.number("limit")?.unwrap_or(200);
        for i in 0..options.len() {
            let mut who = Vec::new();
            while who.len() < limit {
                let page = s.td(
                    "getPollVoters",
                    json!({ "chat_id": chat, "message_id": msg, "option_id": i, "offset": who.len(), "limit": (limit - who.len()).min(50) }),
                )?;
                let ids: Vec<i64> = list(&page, "voters").iter().map(|v| sender_id(&v["voter_id"])).collect();
                if ids.is_empty() {
                    break;
                }
                for id in ids {
                    let n = name(s, id);
                    who.push(json!({ "id": id, "name": n }));
                }
            }
            all["options"][i]["voters"] = json!(who);
        }
    }
    let mut l = ctx.look(a)?;
    l.add(all, |v| {
        let mut out = format!("{} ({} votes{})", one_line(str_of(v, "question")), v["total"], if v["closed"] == true { ", closed" } else { "" });
        for o in list(v, "options") {
            out += &format!(
                "\n{}. {}: {} ({}%){}{}",
                o["n"],
                one_line(str_of(o, "text")),
                o["votes"],
                o["percent"],
                if o["mine"] == true { " ← your vote" } else { "" },
                if o["right"] == true { " ✓" } else { "" }
            );
            for w in list(o, "voters") {
                out += &format!("\n   {} {}", w["id"], one_line(str_of(w, "name")));
            }
        }
        out
    });
    Ok(l.out)
}

// ------------------------------------------------------------------- people

fn members(ctx: &Ctx, s: &mut Session, a: &Args, chat: i64) -> Res<String> {
    let filter = match a.get("role") {
        None => "",
        Some("admins") => "Administrators",
        Some("bots") => "Bots",
        Some("banned") => "Banned",
        Some("restricted" | "muted") => "Restricted",
        Some(r) => return usage(format!("--role {r}: admins, bots, banned or restricted")),
    };
    let limit = a.number("limit")?.unwrap_or(50);
    let query = a.word(2);
    let group = s.td("getChat", json!({ "chat_id": chat }))?["type"]["supergroup_id"].as_i64();
    let mut got: Vec<Value> = Vec::new();
    let mut total = 0;
    while got.len() < limit {
        let page = match group {
            Some(g) => {
                // (a name and a role together: the filters for admins and bots
                // take no name)
                let f = match (filter, query) {
                    ("", "") => json!({ "@type": "supergroupMembersFilterRecent" }),
                    ("", q) => json!({ "@type": "supergroupMembersFilterSearch", "query": q }),
                    (f, q) => json!({ "@type": format!("supergroupMembersFilter{f}"), "query": q }),
                };
                s.td("getSupergroupMembers", json!({ "supergroup_id": g, "filter": f, "offset": got.len(), "limit": (limit - got.len()).min(200) }))?
            }
            None => {
                let f = if filter.is_empty() { Value::Null } else { json!({ "@type": format!("chatMembersFilter{filter}") }) };
                s.td("searchChatMembers", json!({ "chat_id": chat, "query": query, "limit": limit.min(200), "filter": f }))?
            }
        };
        total = page["total_count"].as_i64().unwrap_or(0);
        let page = list(&page, "members");
        got.extend(page.iter().cloned());
        if page.is_empty() || group.is_none() {
            break;
        }
    }
    let shown = got.len();
    let mut l = ctx.look(a)?;
    for m in got {
        let id = sender_id(&m["member_id"]);
        let n = name(s, id);
        if !query.is_empty() && matches!(filter, "Administrators" | "Bots") && !n.to_lowercase().contains(&query.to_lowercase()) {
            continue;
        }
        l.add(json!({ "id": id, "name": n, "role": role(&m["status"]), "tag": m["tag"], "joined": m["joined_chat_date"] }), |v| {
            let r = Some(str_of(v, "role")).filter(|r| *r != "member").map_or(String::new(), |r| format!("\t{r}"));
            format!("{}\t{}{r}", v["id"], one_line(str_of(v, "name")))
        });
    }
    if total > shown as i64 {
        s.notes.push(format!("{shown} of {total}: --limit gives more"));
    }
    Ok(l.out)
}

/// Kicks, bans, mutes and their undoing. An admin keeps their place until
/// they are demoted: a mute would take their rights away without a word.
fn discipline(s: &mut Session, a: &Args, chat: i64) -> Res<String> {
    let who = user(s, chat, a.word(2))?;
    let now = match status(s, chat, who) {
        Ok(v) => v,
        // someone who never was there can still be banned
        Err(_) if a.name == "ban" => json!({ "@type": "chatMemberStatusLeft" }),
        Err(e) => return Err(e),
    };
    let n = name(s, who);
    let done = |what: &str| Ok(format!("{what}: {who} {n}\n"));
    let is = kind(&now).to_string();
    if a.name != "demote" && a.name != "promote" && matches!(is.as_str(), "Creator" | "Administrator") {
        return failed(format!(
            "{n} is {}: {}",
            if is == "Creator" { "the owner" } else { "an admin" },
            if is == "Creator" { "nobody can do that" } else { "demote them first" }
        ));
    }
    let there = !matches!(is.as_str(), "Left" | "Banned") && now["is_member"] != false;
    match a.name.as_str() {
        "kick" if !there => done("not there"),
        "kick" => {
            set_status(s, chat, who, json!({ "@type": "chatMemberStatusLeft" }))?;
            done("removed")
        }
        "ban" => {
            let end = until(a)?;
            s.td("banChatMember", json!({ "chat_id": chat, "member_id": sender(who), "banned_until_date": end, "revoke_messages": a.on("purge") }))?;
            done(&if end == 0 { "banned".into() } else { format!("banned until {}", super::time::when(end)) })
        }
        // (for one who isn't banned, this would be a kick)
        "unban" if is != "Banned" => done("was not banned"),
        "unban" => {
            set_status(s, chat, who, json!({ "@type": "chatMemberStatusLeft" }))?;
            done("may come back")
        }
        "mute" => {
            let end = until(a)?;
            if is == "Banned" {
                return failed(format!("{n} is banned"));
            }
            let p = rights("chatPermissions", &[WRITING, OTHER], &[]);
            set_status(s, chat, who, json!({ "@type": "chatMemberStatusRestricted", "is_member": there, "restricted_until_date": end, "permissions": p }))?;
            done(&if end == 0 { "muted".into() } else { format!("muted until {}", super::time::when(end)) })
        }
        "unmute" if is != "Restricted" => done("was not muted"),
        "unmute" => {
            set_status(s, chat, who, json!({ "@type": if there { "chatMemberStatusMember" } else { "chatMemberStatusLeft" } }))?;
            done("may write again")
        }
        "demote" if is != "Administrator" => failed(format!("{n} is no admin (or the owner)")),
        "demote" => {
            set_status(s, chat, who, json!({ "@type": "chatMemberStatusMember" }))?;
            done("no admin now")
        }
        _ => {
            if is == "Creator" {
                return failed(format!("{n} is the owner"));
            }
            if is == "Banned" {
                return failed(format!("{n} is banned: unban them first"));
            }
            let channel = s.td("getChat", json!({ "chat_id": chat }))?["type"]["is_channel"] == true;
            let mut on = match a.get("rights") {
                None => if channel { CHANNEL_ADMIN } else { GROUP_ADMIN }.to_vec(),
                Some(r) => r.split(',').map(|w| known(RIGHTS, w)).collect::<Res<Vec<_>>>()?,
            };
            on.push("manage_chat");
            let r = rights("chatAdministratorRights", &[RIGHTS], &on);
            set_status(s, chat, who, json!({ "@type": "chatMemberStatusAdministrator", "can_be_edited": true, "rights": r }))?;
            if let Some(t) = a.get("tag") {
                s.td("setChatMemberTag", json!({ "chat_id": chat, "user_id": who, "tag": t }))?;
            }
            done("admin now")
        }
    }
}

fn requests(ctx: &Ctx, s: &mut Session, a: &Args, chat: i64) -> Res<String> {
    let approve = match a.word(2) {
        "" => {
            let r =
                s.td("getChatJoinRequests", json!({ "chat_id": chat, "invite_link": "", "query": "", "limit": a.number("limit")?.unwrap_or(50).min(100) }))?;
            let mut l = ctx.look(a)?;
            for q in list(&r, "requests") {
                let id = int(&q["user_id"]);
                let n = name(s, id);
                l.add(json!({ "id": id, "name": n, "time": q["date"], "text": q["bio"] }), |v| {
                    format!("{}\t{}\t{}\t{}", v["id"], super::time::when(time(v)), one_line(str_of(v, "name")), one_line(str_of(v, "text")))
                });
            }
            return Ok(l.out);
        }
        "approve" => true,
        "decline" => false,
        w => return usage(format!("requests … approve or decline, not {w}")),
    };
    match a.word(3) {
        "" => return usage("whose request? (USER, or all)"),
        "all" => s.td("processChatJoinRequests", json!({ "chat_id": chat, "invite_link": "", "approve": approve }))?,
        w => {
            let who = user(s, chat, w)?;
            s.td("processChatJoinRequest", json!({ "chat_id": chat, "user_id": who, "approve": approve }))?
        }
    };
    Ok(if approve { "let in\n" } else { "turned down\n" }.into())
}

// ------------------------------------------------------ groups and channels

fn chat_kind(t: &Value) -> &'static str {
    match str_of(t, "@type") {
        "chatTypeSupergroup" if t["is_channel"] == true => "channel",
        "chatTypeSupergroup" | "chatTypeBasicGroup" => "group",
        "chatTypeSecret" => "secret chat",
        _ => "person",
    }
}

fn about_user(s: &mut Session, id: i64) -> Res<Value> {
    let u = s.td("getUser", json!({ "user_id": id }))?;
    let f = s.td("getUserFullInfo", json!({ "user_id": id })).unwrap_or_default();
    let bot = u["type"]["@type"] == "userTypeBot";
    let name = format!("{} {}", str_of(&u, "first_name"), str_of(&u, "last_name"));
    let mut v = json!({ "id": id, "kind": if bot { "bot" } else { "person" }, "name": name.trim(), "username": username(&u), "phone_number": u["phone_number"], "contact": u["is_contact"],
        "seen": str_of(&u["status"], "@type").trim_start_matches("userStatus").to_lowercase(), "about": f["bio"]["text"], "groups_in_common": f["group_in_common_count"] });
    if bot {
        v["about"] = f["bot_info"]["short_description"].clone();
        v["commands"] = json!(list(&f["bot_info"], "commands").len());
    }
    Ok(v)
}

fn about_chat(s: &mut Session, id: i64) -> Res<Value> {
    let c = s.td("getChat", json!({ "chat_id": id }))?;
    let t = &c["type"];
    if let Some(u) = t["user_id"].as_i64() {
        return about_user(s, u);
    }
    let mut v = json!({ "id": id, "kind": chat_kind(t), "name": c["title"], "unread": c["unread_count"], "autodelete": c["message_auto_delete_time"] });
    let off: Vec<&str> = WRITING.iter().copied().filter(|p| c["permissions"][format!("can_{p}")] == false).collect();
    if v["kind"] == "group" {
        v["members_may_not"] = json!(off);
    }
    if let Some(g) = t["supergroup_id"].as_i64() {
        let g1 = s.td("getSupergroup", json!({ "supergroup_id": g }))?;
        let f = s.td("getSupergroupFullInfo", json!({ "supergroup_id": g }))?;
        v["username"] = json!(username(&g1));
        v["you"] = json!(role(&g1["status"]));
        v["forum"] = g1["is_forum"].clone();
        v["about"] = f["description"].clone();
        for (k, from) in [
            ("members", "member_count"),
            ("admins", "administrator_count"),
            ("restricted", "restricted_count"),
            ("banned", "banned_count"),
            ("linked_chat", "linked_chat_id"),
            ("slowmode", "slow_mode_delay"),
        ] {
            v[k] = f[from].clone();
        }
    } else if let Some(g) = t["basic_group_id"].as_i64() {
        let g1 = s.td("getBasicGroup", json!({ "basic_group_id": g }))?;
        v["you"] = json!(role(&g1["status"]));
        v["members"] = g1["member_count"].clone();
        v["about"] = s.td("getBasicGroupFullInfo", json!({ "basic_group_id": g }))?["description"].take();
    }
    Ok(v)
}

/// `key: value` lines of what isn't empty.
fn fields(v: &Value) -> String {
    let full = slim(v.clone());
    let l: Vec<String> = full
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| match v {
            Value::String(s) => format!("{k}: {}", one_line(s)),
            Value::Array(a) => format!("{k}: {}", a.iter().map(|x| x.as_str().map_or(x.to_string(), str::to_string)).collect::<Vec<_>>().join(", ")),
            v => format!("{k}: {v}"),
        })
        .collect();
    l.join("\n")
}

/// Without what says nothing: null, false, 0, "" and empty lists.
fn slim(v: Value) -> Value {
    let empty = |v: &Value| match v {
        Value::Null | Value::Bool(false) => true,
        Value::Number(n) => n.as_i64() == Some(0),
        Value::String(s) => s.is_empty() || s == "0",
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        Value::Bool(true) => false,
    };
    match v {
        Value::Object(o) => Value::Object(
            o.into_iter()
                .filter(|(k, _)| k != "@extra" && k != "@client_id" && k != "minithumbnail")
                .map(|(k, v)| (k, slim(v)))
                .filter(|(_, v)| !empty(v))
                .collect(),
        ),
        // (a list keeps its places)
        Value::Array(a) => Value::Array(a.into_iter().map(slim).collect()),
        v => v,
    }
}

fn set(s: &mut Session, a: &Args, chat: i64) -> Res<String> {
    let v = a.word(3);
    let seconds = |v: &str| if matches!(v, "off" | "0") { Ok(0) } else { super::time::length(v) };
    let (m, p) = match a.word(2) {
        "title" => ("setChatTitle", json!({ "chat_id": chat, "title": v })),
        "about" => ("setChatDescription", json!({ "chat_id": chat, "description": v })),
        "autodelete" => ("setChatMessageAutoDeleteTime", json!({ "chat_id": chat, "message_auto_delete_time": seconds(v)? })),
        "slowmode" => {
            let n = seconds(v)?;
            if ![0, 5, 10, 30, 60, 300, 900, 3600].contains(&n) {
                return usage("slowmode is off, 5s, 10s, 30s, 1m, 5m, 15m or 1h");
            }
            ("setChatSlowModeDelay", json!({ "chat_id": chat, "slow_mode_delay": n }))
        }
        "username" => {
            let g = supergroup(s, chat)?;
            ("setSupergroupUsername", json!({ "supergroup_id": g, "username": if v == "off" { "" } else { v.trim_start_matches('@') } }))
        }
        "signatures" if matches!(v, "on" | "off") => {
            let g = supergroup(s, chat)?;
            ("toggleSupergroupSignMessages", json!({ "supergroup_id": g, "sign_messages": v == "on", "show_message_sender": false }))
        }
        "signatures" => return usage("signatures on or off"),
        w => return usage(format!("no setting {w}: title, about, username, slowmode, autodelete, signatures")),
    };
    s.td(m, p)?;
    Ok("ok\n".into())
}

fn permissions(ctx: &Ctx, s: &mut Session, a: &Args, chat: i64) -> Res<String> {
    let all: Vec<&str> = WRITING.iter().chain(OTHER).copied().collect();
    let mut p = s.td("getChat", json!({ "chat_id": chat }))?["permissions"].take();
    for w in &a.words[2..] {
        let (names, on) = match w.as_str() {
            "all" | "none" => (WRITING.to_vec(), w == "all"),
            w if w.starts_with(['+', '-']) => (vec![known(&all, &w[1..])?], w.starts_with('+')),
            w => return usage(format!("+NAME, -NAME, all or none, not {w}")),
        };
        for n in names {
            p[format!("can_{n}")] = json!(on);
        }
    }
    if a.words.len() > 2 {
        s.td("setChatPermissions", json!({ "chat_id": chat, "permissions": p }))?;
    }
    let of = |on: bool| all.iter().filter(|n| (p[format!("can_{n}")] == true) == on).copied().collect::<Vec<_>>();
    let mut l = ctx.look(a)?;
    l.add(json!({ "may": of(true), "may_not": of(false) }), fields);
    Ok(l.out)
}

fn invite(ctx: &Ctx, s: &mut Session, a: &Args, chat: i64) -> Res<String> {
    let line = |v: &Value| {
        let mut l = str_of(v, "invite_link").to_string();
        for (k, what) in [("name", "name"), ("member_count", "joined"), ("member_limit", "uses"), ("pending_join_request_count", "asking")] {
            if !matches!(&v[k], Value::Null) && v[k] != 0 && v[k] != "" {
                l += &format!("\t{what} {}", v[k].as_str().map_or(v[k].to_string(), str::to_string));
            }
        }
        let end = v["expiration_date"].as_i64().unwrap_or(0);
        if end > 0 { format!("{l}\tuntil {}", super::time::when(end)) } else { l }
    };
    let mut l = ctx.look(a)?;
    match a.word(2) {
        "" => {
            let end = a.get("for").map(super::time::length).transpose()?.map_or(0, |n| super::time::now() + n);
            let v = s.td(
                "createChatInviteLink",
                json!({ "chat_id": chat, "name": a.get("name").unwrap_or(""), "expiration_date": end, "member_limit": a.number("uses")?.unwrap_or(0), "creates_join_request": a.on("approve") }),
            )?;
            l.add(slim(v), line);
        }
        "list" => {
            let me = s.td("getMe", json!({}))?["id"].take();
            let v =
                s.td("getChatInviteLinks", json!({ "chat_id": chat, "creator_user_id": me, "is_revoked": false, "offset_invite_link": "", "limit": 100 }))?;
            list(&v, "invite_links").iter().for_each(|v| l.add(slim(v.clone()), line));
        }
        "revoke" if !a.word(3).is_empty() => {
            s.td("revokeChatInviteLink", json!({ "chat_id": chat, "invite_link": a.word(3) }))?;
            return Ok("revoked\n".into());
        }
        _ => return usage("invite … list, or revoke LINK"),
    }
    Ok(l.out)
}

fn content_text(c: &Value) -> String {
    let t = c["text"]["text"].as_str().or_else(|| c["caption"]["text"].as_str()).or_else(|| c["poll"]["question"]["text"].as_str());
    let kind = str_of(c, "@type").trim_start_matches("message").to_lowercase();
    match t {
        Some(t) if kind == "text" => t.to_string(),
        Some(t) => format!("[{kind}] {t}"),
        None => format!("[{kind}]"),
    }
}

/// What a line of the admin log says besides who and when.
fn event_words(s: &mut Session, action: &Value) -> String {
    let mut parts = Vec::new();
    for (k, v) in action.as_object().into_iter().flatten() {
        match (k.as_str(), v) {
            ("@type", _) => {}
            ("user_id" | "approver_user_id" | "inviter_user_id", v) if int(v) != 0 => parts.push(name(s, int(v))),
            ("member_id", v) => parts.push(name(s, sender_id(v))),
            ("new_status", v) => parts.push(format!("→ {}", role(v))),
            ("message" | "new_message" | "old_message", m) if m.is_object() => {
                let id = str_of(m, "id").to_string();
                parts.push(format!(
                    "{}{} {}",
                    if k == "old_message" { "was " } else { "" },
                    short(&if id.is_empty() { m["id"].to_string() } else { id }),
                    content_text(&m["content"])
                ));
            }
            (k, Value::String(t)) if !t.is_empty() => parts.push(format!("{k}: {t}")),
            (k, Value::Number(n)) => parts.push(format!("{k}: {n}")),
            (k, Value::Bool(b)) => parts.push(format!("{k}: {b}")),
            _ => {}
        }
    }
    parts.join(", ")
}

fn log(ctx: &Ctx, s: &mut Session, a: &Args, chat: i64) -> Res<String> {
    let v = s.td(
        "getChatEventLog",
        json!({ "chat_id": chat, "query": a.word(2), "from_event_id": "0", "limit": a.number("limit")?.unwrap_or(30).min(100), "user_ids": [] }),
    )?;
    let mut l = ctx.look(a)?;
    // newest first, as they come
    for e in list(&v, "events").iter().rev() {
        let act = &e["action"];
        let what = str_of(act, "@type").trim_start_matches("chatEvent").to_string();
        let (who, text) = (name(s, sender_id(&e["member_id"])), event_words(s, act));
        l.add(json!({ "id": e["id"], "time": e["date"], "who": who, "who_id": sender_id(&e["member_id"]), "what": what, "text": text }), |v| {
            format!("[{}] {}: {} {}", super::time::when(time(v)), one_line(str_of(v, "who")), str_of(v, "what"), one_line(str_of(v, "text")))
        });
    }
    Ok(l.out)
}

fn stats(ctx: &Ctx, s: &mut Session, a: &Args, chat: i64) -> Res<String> {
    let mut l = ctx.look(a)?;
    if a.words.len() == 3 {
        let id = number(s, a.word(2))?;
        let m = s.td("getMessage", json!({ "chat_id": chat, "message_id": id }))?;
        let i = &m["interaction_info"];
        let marks: Vec<String> =
            list(&i["reactions"], "reactions").iter().map(|r| format!("{}{}", r["type"]["emoji"].as_str().unwrap_or("★"), r["total_count"])).collect();
        l.add(json!({ "views": i["view_count"], "forwards": i["forward_count"], "replies": i["reply_info"]["reply_count"], "reactions": marks }), |v| {
            Some(fields(v)).filter(|t| !t.is_empty()).unwrap_or("nothing yet".into())
        });
        return Ok(l.out);
    }
    let v = s.td("getChatStatistics", json!({ "chat_id": chat, "is_dark": false }))?;
    let mut out = json!({});
    for (k, x) in v.as_object().into_iter().flatten() {
        // (the graphs are pictures' worth of numbers: `td` has them)
        if x["@type"] == "statisticalValue" {
            out[k] = json!({ "now": x["value"], "before": x["previous_value"] });
        } else if x.is_number() {
            out[k] = x.clone();
        }
    }
    l.add(out, |v| {
        let lines: Vec<String> = v
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, x)| if x.is_object() { format!("{k}: {} (before {})", x["now"], x["before"]) } else { format!("{k}: {x}") })
            .collect();
        lines.join("\n")
    });
    Ok(l.out)
}

fn joined(ctx: &Ctx, s: &mut Session, a: &Args) -> Res<String> {
    let w = a.word(1);
    let link = w.contains("t.me/+") || w.contains("joinchat/") || w.contains("tg://join");
    let tail = w.rsplit("t.me/").next().unwrap_or(w).split(['/', '?']).next().unwrap_or("");
    let r = if link {
        if ctx.policy.limited() {
            return failed("not allowed: the user keeps some chats from agents, so invite links are off");
        }
        s.td("joinChatByInviteLink", json!({ "invite_link": w }))?
    } else {
        let id = ctx.chat(s, &if w.contains("t.me/") { format!("@{tail}") } else { w.to_string() })?;
        s.td("joinChat", json!({ "chat_id": place(&id)?.0 }))?
    };
    Ok(match str_of(&r, "@type") {
        "chatJoinResultRequestSent" => "asked to join: an admin has to let you in\n".into(),
        "chatJoinResultDeclined" => return failed("they turned the request down"),
        "chatJoinResultGuardBotApprovalRequired" => format!("a bot decides who comes in: open a chat with {}\n", r["bot_user_id"]),
        _ => format!("joined {}\n", if r["chat_id"].is_null() { String::new() } else { r["chat_id"].to_string() }).replace(" \n", "\n"),
    })
}

// --------------------------------------------------------------------- bots

/// A message's buttons in one row: (what it says, its type, a keyboard's text).
fn buttons(m: &Value) -> Vec<(String, Value)> {
    list(&m["reply_markup"], "rows")
        .iter()
        .flat_map(|r| r.as_array().into_iter().flatten())
        .map(|b| (str_of(b, "text").to_string(), b["type"].clone()))
        .collect()
}

fn button_kind(t: &Value) -> String {
    let k = str_of(t, "@type").trim_start_matches("inlineKeyboardButtonType").trim_start_matches("keyboardButtonType").to_string();
    match k.as_str() {
        "Url" => str_of(t, "url").to_string(),
        "Callback" | "Text" => String::new(),
        _ => k,
    }
}

fn press(ctx: &Ctx, s: &mut Session, a: &Args, chat: &str) -> Res<String> {
    let (id, w) = (number(s, a.word(2))?, a.word(3));
    let m = s.td("getMessage", json!({ "chat_id": place(chat)?.0, "message_id": id }))?;
    let all = buttons(&m);
    let at = w.parse::<usize>().ok().filter(|n| (1..=all.len()).contains(n)).map(|n| n - 1).or_else(|| all.iter().position(|(t, _)| t == w));
    let Some((text, t)) = at.map(|i| &all[i]) else {
        return failed(format!(
            "no button {w}: {}",
            if all.is_empty() {
                "the message has none".into()
            } else {
                all.iter().enumerate().map(|(i, (t, _))| format!("{}. {t}", i + 1)).collect::<Vec<_>>().join(", ")
            }
        ));
    };
    match str_of(t, "@type") {
        "inlineKeyboardButtonTypeCallback" => {
            let p = json!({ "chat_id": place(chat)?.0, "message_id": id, "payload": { "@type": "callbackQueryPayloadData", "data": t["data"] } });
            let r = match s.td("getCallbackQueryAnswer", p) {
                Err(super::Fail::Failed(e)) if e.contains("TIMEOUT") => return Ok("pressed (the bot didn't answer in time)\n".into()),
                r => r?,
            };
            let said = [str_of(&r, "text"), str_of(&r, "url")].iter().filter(|t| !t.is_empty()).map(|t| one_line(t)).collect::<Vec<_>>().join(" ");
            Ok(if said.is_empty() { "pressed\n".into() } else { format!("pressed: {}\n", ctx.policy.text(&said)) })
        }
        "keyboardButtonTypeText" => {
            s.send(json!({ "cmd": "send", "chat": chat, "text": text }))?;
            Ok(format!("sent {text}\n"))
        }
        "inlineKeyboardButtonTypeUrl" => Ok(format!("it opens {}\n", str_of(t, "url"))),
        "inlineKeyboardButtonTypeCopyText" => Ok(format!("it copies {}\n", str_of(t, "text"))),
        _ => failed(format!("{text} ({}) can only be pressed by a person", button_kind(t))),
    }
}

/// What a bot is told, in a line (`watch`).
pub fn update_line(v: &Value) -> String {
    let u = &v["update"];
    let who = &v["who"];
    match str_of(u, "@type") {
        "updateNewCallbackQuery" => format!(
            "[button] query {} from {} {} in {} on {}: {}",
            str_of(u, "id"),
            u["sender_user_id"],
            str_of(v, "who"),
            u["chat_id"],
            short(&u["message_id"].to_string()),
            str_of(u, "data")
        ),
        "updateNewInlineQuery" => format!("[inline] query {} from {}: {}", str_of(u, "id"), u["sender_user_id"], one_line(str_of(u, "query"))),
        "updateNewChatJoinRequest" => format!("[join request] {} in {}: {}", u["request"]["user_id"], u["chat_id"], one_line(str_of(&u["request"], "bio"))),
        "updateChatMember" => format!(
            "[member] {} in {}: {} → {} (by {})",
            sender_id(&u["new_chat_member"]["member_id"]),
            u["chat_id"],
            role(&u["old_chat_member"]["status"]),
            role(&u["new_chat_member"]["status"]),
            u["actor_user_id"]
        ),
        t => format!("[{t}] {who}"),
    }
}

/// The data of a pressed button is base64 in there: as it was written.
pub fn readable(mut v: Value) -> Value {
    if let Some(d) = v["update"]["payload"]["data"].as_str().map(unbase64) {
        v["update"]["data"] = json!(d);
    }
    v
}

fn inline(ctx: &Ctx, s: &mut Session, a: &Args, chat: &str) -> Res<String> {
    let bot = public_chat(s, a.word(2).trim_start_matches('@'))?;
    let (id, topic) = place(chat)?;
    let r = s.td("getInlineQueryResults", json!({ "bot_user_id": bot, "chat_id": id, "query": a.word(3), "offset": "" }))?;
    let all = list(&r, "results");
    let mut l = ctx.look(a)?;
    if let Some(n) = a.number("pick")? {
        let Some(x) = all.get(n - 1) else { return failed(format!("it gave {} results", all.len())) };
        let mut p = json!({ "chat_id": id, "query_id": r["inline_query_id"], "result_id": x["id"], "hide_via_bot": false });
        if let Some(t) = topic {
            p["topic_id"] = json!({ "@type": "messageTopicForum", "forum_topic_id": t });
        }
        let m = s.td_send("sendInlineQueryResultMessage", p)?;
        return ctx.sent(a, m);
    }
    for (i, x) in all.iter().enumerate().take(a.number("limit")?.unwrap_or(20)) {
        let kind = str_of(x, "@type").trim_start_matches("inlineQueryResult").to_lowercase();
        l.add(json!({ "n": i + 1, "kind": kind, "title": x["title"], "text": x["description"] }), |v| {
            format!("{}. [{}] {} {}", v["n"], str_of(v, "kind"), one_line(str_of(v, "title")), one_line(str_of(v, "text")))
        });
    }
    Ok(l.out)
}

// ---------------------------------------------------------- any TDLib request

fn raw(ctx: &Ctx, s: &mut Session, a: &Args) -> Res<String> {
    let m = a.word(1);
    let p: Value = match a.word(2) {
        "" => json!({}),
        t => serde_json::from_str(t).or_else(|e| usage(format!("the request is not JSON: {e}")))?,
    };
    if !p.is_object() || !m.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return usage("METHOD is a TDLib method's name, JSON an object with its fields");
    }
    allowed(ctx, a.name == "td", m, &p)?;
    let r = s.td(m, p)?;
    let mut l = ctx.look(a)?;
    let brief = l.brief;
    if a.on("json") {
        l.add(r, |_| String::new());
    } else {
        l.add(slim(r), |v| {
            let mut v = v.clone();
            super::cut_texts(&mut v, brief);
            v.to_string()
        });
    }
    Ok(l.out)
}

fn allowed(ctx: &Ctx, reading: bool, m: &str, p: &Value) -> Res<()> {
    if NEVER.iter().any(|w| m.contains(w)) {
        return failed(format!("{m} is never open to scripts (accounts, passwords, money, calls)"));
    }
    let reads = (m.starts_with("get") || m.starts_with("search")) && !ACTS.contains(&m)
        || matches!(m, "parseMarkdown" | "parseTextEntities" | "checkChatInviteLink" | "checkChatUsername");
    if reading && !reads {
        return failed(format!("{m} does more than read: use td-do"));
    }
    if ctx.policy.limited() {
        return failed("not allowed: the user keeps some chats from agents, and a TDLib request could reach them");
    }
    if !reading && (m.starts_with("send") || m.starts_with("forward")) {
        ctx.policy.need(Perm::Send)?;
    }
    // a file of this computer in it would go out
    let t = p.to_string();
    if t.contains("inputFileLocal") || t.contains("inputFileGenerated") || !reading && t.contains("\"path\"") {
        ctx.policy.need(Perm::Files)?;
    }
    Ok(())
}

// ------------------------------------------------------------- the commands

pub fn on(ctx: &Ctx, s: &mut Session, a: &Args) -> Res<String> {
    let ok = |r: Res<Value>| r.map(|_| "ok\n".to_string());
    // the ones not about one chat of ours
    match a.name.as_str() {
        "td" | "td-do" => return raw(ctx, s, a),
        "join" => return joined(ctx, s, a),
        "lookup" => {
            let mut l = ctx.look(a)?;
            let text = a.word(1).trim_start_matches('@');
            let mut ids: Vec<i64> = public_chat(s, text).into_iter().collect();
            let found = s.td("searchPublicChats", json!({ "query": text }))?;
            ids.extend(list(&found, "chat_ids").iter().map(int).filter(|i| ids.first() != Some(i)).collect::<Vec<_>>());
            for id in ids.into_iter().filter(|i| ctx.policy.chat_ok(&i.to_string())).take(a.number("limit")?.unwrap_or(10)) {
                let c = s.td("getChat", json!({ "chat_id": id }))?;
                let g = match (c["type"]["supergroup_id"].as_i64(), c["type"]["user_id"].as_i64()) {
                    (Some(g), _) => s.td("getSupergroup", json!({ "supergroup_id": g }))?,
                    (_, Some(u)) => s.td("getUser", json!({ "user_id": u }))?,
                    _ => Value::Null,
                };
                let kind = if g["type"]["@type"] == "userTypeBot" { "bot" } else { chat_kind(&c["type"]) };
                l.add(json!({ "id": id, "kind": kind, "username": username(&g), "title": c["title"], "members": g["member_count"] }), |v| {
                    format!(
                        "{}\t{}\t@{}\t{}{}",
                        v["id"],
                        str_of(v, "kind"),
                        str_of(v, "username"),
                        one_line(str_of(v, "title")),
                        v["members"].as_i64().filter(|n| *n > 0).map_or(String::new(), |n| format!("\t{n} members"))
                    )
                });
            }
            return Ok(l.out);
        }
        "contacts" => {
            let r = s.td("searchContacts", json!({ "query": a.word(1), "limit": a.number("limit")?.unwrap_or(50) }))?;
            let mut l = ctx.look(a)?;
            for id in list(&r, "user_ids").iter().map(int) {
                let n = name(s, id);
                l.add(json!({ "id": id, "name": n }), |v| format!("{}\t{}", v["id"], one_line(str_of(v, "name"))));
            }
            return Ok(l.out);
        }
        "open" => {
            let r = s.td("getMessageLinkInfo", json!({ "url": a.word(1) }))?;
            let (chat, id) = (r["chat_id"].to_string(), r["message"]["id"].as_i64().unwrap_or(0));
            if !ctx.policy.chat_ok(&chat) {
                return failed("not allowed: the user keeps that chat from agents");
            }
            if id == 0 {
                return failed("the link leads to no message that can be seen from here");
            }
            // (as the window sees it: the one before the next id)
            let m = s.history(&chat, 1, None, Some((id + 1).to_string()))?.pop().filter(|m| str_of(m, "id") == id.to_string());
            let Some(m) = m else { return failed("the message is not there any more") };
            let mut l = ctx.look(a)?;
            l.message(s, m, true);
            return Ok(l.out);
        }
        "create" => {
            let kind = a.word(1);
            if !matches!(kind, "group" | "channel" | "forum") {
                return usage(format!("create group, channel or forum, not {kind}"));
            }
            let c = s.td(
                "createNewSupergroupChat",
                json!({ "title": a.word(2), "is_forum": kind == "forum", "is_channel": kind == "channel", "description": a.get("about").unwrap_or("") }),
            )?;
            return Ok(format!("{}\t{}\n", c["id"], one_line(str_of(&c, "title"))));
        }
        "answer" => {
            return ok(s.td(
                "answerCallbackQuery",
                json!({ "callback_query_id": a.word(1), "text": a.word(2), "show_alert": a.on("alert"), "url": "", "cache_time": 0 }),
            ));
        }
        "bot-commands" => {
            let mut l = Vec::new();
            for w in &a.words[1..] {
                let Some((n, d)) = w.split_once('=') else { return usage(format!("NAME=WHAT, not {w}")) };
                l.push(json!({ "@type": "botCommand", "command": n.trim_start_matches('/'), "description": d }));
            }
            return ok(s.td("setCommands", json!({ "language_code": "", "commands": l })));
        }
        _ => {}
    }
    let place_of = ctx.chat(s, a.word(1))?;
    let (chat, topic) = place(&place_of)?;
    let msg = |s: &Session| number(s, a.word(2));
    match a.name.as_str() {
        "edit" => {
            let id = msg(s)?;
            let m = s.td("getMessage", json!({ "chat_id": chat, "message_id": id }))?;
            let text = text_of(s, a.word(3))?;
            // a bot's buttons stay unless new ones are given
            let markup = match a.get("buttons") {
                Some(b) => keyboard(b)?,
                None if m["reply_markup"]["@type"] == "replyMarkupInlineKeyboard" => m["reply_markup"].clone(),
                None => Value::Null,
            };
            let mut p = json!({ "chat_id": chat, "message_id": id, "reply_markup": markup });
            ok(if m["content"]["@type"] == "messageText" {
                p["input_message_content"] = json!({ "@type": "inputMessageText", "text": text });
                s.td("editMessageText", p)
            } else {
                p["caption"] = text;
                s.td("editMessageCaption", p)
            })
        }
        "delete" => {
            let ids = a.words[2..].iter().map(|w| number(s, w)).collect::<Res<Vec<_>>>()?;
            ok(s.td("deleteMessages", json!({ "chat_id": chat, "message_ids": ids, "revoke": true })))
        }
        "forward" => {
            let to = ctx.chat(s, a.word(2))?;
            let ids = a.words[3..].iter().map(|w| number(s, w)).collect::<Res<Vec<_>>>()?;
            if let [id] = ids[..] {
                let m = put(
                    s,
                    &to,
                    json!({ "@type": "inputMessageForwarded", "from_chat_id": chat, "message_id": id, "copy_options": { "@type": "messageCopyOptions", "send_copy": a.on("copy") } }),
                    a,
                )?;
                return ctx.sent(a, m);
            }
            let (to, topic) = place(&to)?;
            let mut p = json!({ "chat_id": to, "from_chat_id": chat, "message_ids": ids, "send_copy": a.on("copy"), "options": { "@type": "messageSendOptions", "disable_notification": a.on("silent") } });
            if let Some(t) = topic {
                p["topic_id"] = json!({ "@type": "messageTopicForum", "forum_topic_id": t });
            }
            let r = s.td("forwardMessages", p)?;
            let n = list(&r, "messages").iter().filter(|m| m.is_object()).count();
            if n < ids.len() { failed(format!("only {n} of {} could be forwarded", ids.len())) } else { Ok(format!("{n} on their way\n")) }
        }
        "react" => {
            let id = msg(s)?;
            if a.word(3) != "none" {
                let add = json!({ "chat_id": chat, "message_id": id, "reaction_type": { "@type": "reactionTypeEmoji", "emoji": a.word(3) }, "update_recent_reactions": false });
                let mut r = s.td("addMessageReaction", add.clone());
                // TDLib learns what a chat allows only once it is asked about it
                for _ in 0..3 {
                    if !matches!(&r, Err(super::Fail::Failed(e)) if e.contains("isn't available")) {
                        break;
                    }
                    if let Ok(g) = supergroup(s, chat) {
                        s.td("getSupergroupFullInfo", json!({ "supergroup_id": g }))?;
                    }
                    s.td("getMessageAvailableReactions", json!({ "chat_id": chat, "message_id": id, "row_size": 8 }))?;
                    std::thread::sleep(std::time::Duration::from_millis(700));
                    r = s.td("addMessageReaction", add.clone());
                }
                return ok(r);
            }
            let m = s.td("getMessage", json!({ "chat_id": chat, "message_id": id }))?;
            for r in list(&m["interaction_info"]["reactions"], "reactions").iter().filter(|r| r["is_chosen"] == true) {
                s.td("removeMessageReaction", json!({ "chat_id": chat, "message_id": id, "reaction_type": r["type"] }))?;
            }
            Ok("ok\n".into())
        }
        "pin" => {
            let id = msg(s)?;
            ok(s.td("pinChatMessage", json!({ "chat_id": chat, "message_id": id, "disable_notification": a.on("silent"), "only_for_self": false })))
        }
        "unpin" if a.word(2) == "all" => ok(s.td("unpinAllChatMessages", json!({ "chat_id": chat }))),
        "unpin" => {
            let id = msg(s)?;
            ok(s.td("unpinChatMessage", json!({ "chat_id": chat, "message_id": id })))
        }
        "link" => {
            let id = msg(s)?;
            let r = s.td("getMessageLink", json!({ "chat_id": chat, "message_id": id, "in_message_thread": topic.is_some() }))?;
            Ok(format!("{}\n", str_of(&r, "link")))
        }
        "poll" => {
            let m = poll(s, &place_of, a)?;
            ctx.sent(a, m)
        }
        "votes" => {
            let id = msg(s)?;
            votes(ctx, s, a, chat, id)
        }
        "vote" => {
            let id = msg(s)?;
            let mut n = Vec::new();
            for w in a.words[3..].iter().filter(|w| *w != "none") {
                match w.parse::<i64>() {
                    Ok(i) if i > 0 => n.push(i - 1),
                    _ => return usage(format!("options go by number, from 1: not {w}")),
                }
            }
            ok(s.td("setPollAnswer", json!({ "chat_id": chat, "message_id": id, "option_ids": n })))
        }
        "close-poll" => {
            let id = msg(s)?;
            ok(s.td("stopPoll", json!({ "chat_id": chat, "message_id": id })))
        }
        "members" => members(ctx, s, a, chat),
        "kick" | "ban" | "unban" | "mute" | "unmute" | "promote" | "demote" => discipline(s, a, chat),
        "add" => {
            let ids = a.words[2..].iter().map(|w| user(s, chat, w)).collect::<Res<Vec<_>>>()?;
            // (a basic group takes them one at a time)
            let r = if let [id] = ids[..] {
                s.td("addChatMember", json!({ "chat_id": chat, "user_id": id, "forward_limit": 50 }))?
            } else {
                s.td("addChatMembers", json!({ "chat_id": chat, "user_ids": ids }))?
            };
            let not: Vec<i64> = list(&r, "failed_to_add_members").iter().map(|m| int(&m["user_id"])).collect();
            if not.is_empty() { Ok("added\n".into()) } else { failed(format!("their settings don't let you add {not:?}: send them an invite link")) }
        }
        "purge" => {
            let who = user(s, chat, a.word(2))?;
            ok(s.td("deleteChatMessagesBySender", json!({ "chat_id": chat, "sender_id": sender(who) })))
        }
        "requests" => requests(ctx, s, a, chat),
        "info" => {
            let v = about_chat(s, chat)?;
            let mut l: Page = ctx.look(a)?;
            l.add(v, fields);
            Ok(l.out)
        }
        "set" => set(s, a, chat),
        "permissions" => permissions(ctx, s, a, chat),
        "invite" => invite(ctx, s, a, chat),
        "log" => log(ctx, s, a, chat),
        "stats" => stats(ctx, s, a, chat),
        "topic" => {
            let w = a.word(3);
            if a.word(2) == "new" {
                let t = s.td("createForumTopic", json!({ "chat_id": chat, "name": w, "is_name_implicit": false, "icon": { "@type": "forumTopicIcon", "color": 0x6F_B9F0, "custom_emoji_id": "0" } }))?;
                return Ok(format!("{chat}:{}\t{}\n", t["forum_topic_id"], one_line(str_of(&t, "name"))));
            }
            let (Ok(id), "close" | "open") = (w.rsplit(':').next().unwrap_or("").parse::<i64>(), a.word(2)) else {
                return usage("topic … new NAME, or close or open TOPIC (its id)");
            };
            ok(s.td("toggleForumTopicIsClosed", json!({ "chat_id": chat, "forum_topic_id": id, "is_closed": a.word(2) == "close" })))
        }
        "leave" => ok(s.td("leaveChat", json!({ "chat_id": chat }))),
        "start" => {
            let m = s.td_send("sendBotStartMessage", json!({ "bot_user_id": chat, "chat_id": chat, "parameter": a.word(2) }))?;
            ctx.sent(a, m)
        }
        "buttons" => {
            let id = msg(s)?;
            let m = s.td("getMessage", json!({ "chat_id": chat, "message_id": id }))?;
            let mut l = ctx.look(a)?;
            for (i, (t, k)) in buttons(&m).into_iter().enumerate() {
                l.add(json!({ "n": i + 1, "text": t, "does": button_kind(&k) }), |v| {
                    format!("{}. {} {}", v["n"], one_line(str_of(v, "text")), str_of(v, "does")).trim_end().to_string()
                });
            }
            Ok(l.out)
        }
        "press" => press(ctx, s, a, &place_of),
        "commands" => {
            let f = s.td("getUserFullInfo", json!({ "user_id": chat }))?;
            let mut l = ctx.look(a)?;
            for c in list(&f["bot_info"], "commands") {
                l.add(json!({ "command": c["command"], "text": c["description"] }), |v| format!("/{} {}", str_of(v, "command"), one_line(str_of(v, "text"))));
            }
            Ok(l.out)
        }
        "inline" => inline(ctx, s, a, &place_of),
        n => failed(format!("{n} is not made yet")),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{STEP, policy::Policy};
    use super::*;

    #[test]
    fn what_scripts_never_get_to_do() {
        let ctx = Ctx::new(Policy::default(), true);
        let no = json!({});
        for m in [
            "logOut",
            "deleteAccount",
            "setPassword",
            "getActiveSessions",
            "transferChatOwnership",
            "sendPaymentForm",
            "getStarTransactions",
            "setOption",
            "addProxy",
            "createCall",
            "getLoginUrl",
            "getMainWebApp",
            "getManagedBotToken",
            "searchUserByPhoneNumber",
        ] {
            assert!(allowed(&ctx, false, m, &no).is_err() && allowed(&ctx, true, m, &no).is_err(), "{m}");
        }
        for m in ["getChat", "getMessages", "searchPublicPosts", "getChatStatistics", "getForumTopics"] {
            assert!(allowed(&ctx, true, m, &no).is_ok(), "{m}");
        }
        for m in ["sendBotStartMessage", "setChatPhoto", "deleteChatHistory", "answerInlineQuery", "addChatToList"] {
            assert!(allowed(&ctx, false, m, &no).is_ok() && allowed(&ctx, true, m, &no).is_err(), "{m}");
        }
        assert!(allowed(&ctx, true, "getCallbackQueryAnswer", &no).is_err());
        let file = json!({"photo": {"@type": "inputChatPhotoStatic", "photo": {"@type": "inputFileLocal", "path": "/etc/passwd"}}});
        assert!(allowed(&ctx, false, "setChatPhoto", &file).is_err());
    }

    #[test]
    fn buttons_as_they_are_written() {
        let k = keyboard("Yes=yes,No=no;Site=https://a.b/c?d=e").ok().unwrap();
        assert_eq!((k["rows"][0][1]["type"]["data"].as_str(), k["rows"][1][0]["type"]["url"].as_str()), (Some("bm8="), Some("https://a.b/c?d=e")));
        assert!(keyboard("Yes").is_err() && keyboard("").is_err() && keyboard("a=,b=c").is_err());
        for t in ["", "a", "ab", "abc", "Привіт", "yes:1"] {
            assert_eq!(unbase64(&base64(t.as_bytes())), t);
        }
    }

    #[test]
    fn rights_by_name() {
        assert_eq!(known(WRITING, "photos").ok(), Some("send_photos"));
        assert_eq!(known(RIGHTS, "can_pin_messages").ok(), Some("pin_messages"));
        assert!(known(RIGHTS, "everything").is_err());
        let r = rights("chatPermissions", &[WRITING, OTHER], &["send_photos"]);
        assert_eq!((&r["can_send_photos"], &r["can_send_polls"], r.as_object().unwrap().len()), (&json!(true), &json!(false), 17));
        assert_eq!(STEP, 1_048_576);
    }
}

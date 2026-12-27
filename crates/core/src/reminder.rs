// Copyright (C) 2026 The Suhina contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! `/remind`: a message in a channel on a given day. The day is typed, or read from the pull
//! request (or issue) the reminder is about, such as *recheck on 2027-01-17* in its title. This
//! module reads the command, decides the moment and writes every text; the worker stores the
//! reminder and its Durable Object's alarm sends it (`BotState::alarm`).

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::access::Access;
use crate::date::{self, Date};
use crate::interaction::Interaction;
use crate::reply::{self, CONTENT_LIMIT, shorten};

pub const NAME: &str = "remind";

/// Most reminders waiting at once.
pub const MOST: usize = 100;
/// Longest note, in characters.
const NOTE_LIMIT: usize = 500;
/// Furthest day, to catch a mistyped year: about five years.
const FURTHEST_MS: u64 = 5 * 366 * 24 * 60 * 60 * 1000;

const NEEDS_SOMETHING: &str = "Give a date, a pull request, or both.";
const BAD_DATE: &str = "I read dates as `2027-01-17` or `17.1.2027`, with a time after a space if \
                        you want one: `2027-01-17 14:30`. Times are in Finland's time; without \
                        one it is 09:00.";
const PAST: &str = "That time has passed. Give a later one.";
const TOO_FAR: &str = "That is more than five years away. Check the year.";
const BAD_ITEM: &str = "Give a pull request as its link or number: \
                        `https://github.com/suhina-daw/suhina-daw/pull/1976` or `1976`. I can \
                        read Suhina's own repository only.";
const NO_CHANNEL: &str = "You cannot write in that channel, so I will not post there for you.";
const BAD_ID: &str = "There is no reminder of yours with that id. `/remind list` shows them.";
pub const FULL: &str = "There are already 100 reminders waiting. Cancel one first.";
pub const NONE: &str = "No reminders are waiting.";

/// Discord's permission bits.
const ADMINISTRATOR: u64 = 1 << 3;
const VIEW_CHANNEL: u64 = 1 << 10;
const SEND_MESSAGES: u64 = 1 << 11;
const SEND_MESSAGES_IN_THREADS: u64 = 1 << 38;

/// Channel types that are threads: announcement, public and private.
const THREADS: [u64; 3] = [10, 11, 12];

pub fn definition() -> Value {
    json!({
        "name": NAME, "type": 1, "contexts": [0], "integration_types": [0],
        "description": "Post a reminder in a channel on a date, given or read from a pull request",
        "default_member_permissions": "0",
        "options": [
            {
                "name": "add", "type": 1,
                "description": "Set a reminder: give a date, a pull request that names one, or both",
                "options": [
                    { "name": "date", "type": 3, "max_length": 40,
                      "description": "2027-01-17 or 17.1.2027, and a time if not 09:00 (Finland)" },
                    { "name": "pr", "type": 3, "max_length": 200,
                      "description": "Link or number; without a date, the date it names is used" },
                    { "name": "note", "type": 3, "max_length": NOTE_LIMIT,
                      "description": "What to remind about" },
                    { "name": "channel", "type": 7, "channel_types": [0, 5, 10, 11, 12],
                      "description": "Where to post it; this channel if not given" },
                ],
            },
            {
                "name": "list", "type": 1,
                "description": "Your waiting reminders (triagers see everyone's)",
            },
            {
                "name": "cancel", "type": 1,
                "description": "Remove a waiting reminder",
                "options": [
                    { "name": "id", "type": 3, "required": true, "max_length": 20,
                      "description": "The id from /remind list" },
                ],
            },
        ],
    })
}

/// What `/remind` was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Task {
    Add(Request),
    /// The reminders of `whose`; `None` is everyone's.
    List {
        whose: Option<String>,
    },
    Cancel {
        id: String,
        whose: Option<String>,
    },
}

/// A reminder as asked for, before the pull request has been read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    owner: String,
    channel: String,
    note: Option<String>,
    /// The moment typed, in milliseconds since the epoch.
    moment: Option<u64>,
    /// The pull request or issue it is about.
    pub item: Option<u64>,
}

/// The pull request or issue a reminder is about, as GitHub answers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub number: u64,
    pub title: String,
    pub body: String,
}

impl Item {
    /// From `GET /repos/{repo}/issues/{number}`, which knows pull requests too.
    pub fn from_answer(answer: &Value) -> Option<Self> {
        Some(Self {
            number: answer.get("number")?.as_u64()?,
            title: answer.get("title")?.as_str()?.to_owned(),
            // An empty description is null.
            body: answer
                .get("body")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        })
    }
}

/// A waiting reminder, as the bot keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reminder {
    pub id: String,
    pub owner: String,
    pub channel: String,
    /// When it was asked for, in milliseconds since the epoch; a failed try does not move it.
    pub at: u64,
    note: Option<String>,
    /// Number and title of the pull request or issue.
    item: Option<(u64, String)>,
    /// Tries that failed.
    #[serde(default)]
    pub failed: u32,
}

/// Reads the command. An `Err` is what to tell the person.
pub fn read(
    interaction: &Interaction,
    access: Access,
    repository: &str,
) -> Result<Task, &'static str> {
    let owner = interaction.user_id().unwrap_or_default().to_owned();
    let whose = (!access.triage).then(|| owner.clone());
    match interaction.subcommand() {
        Some("list") => Ok(Task::List { whose }),
        Some("cancel") => {
            let id = interaction.option_str("id").unwrap_or_default().trim();
            // Ids are short hexadecimal: anything else is not put in a storage key.
            let valid =
                !id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_hexdigit());
            if !valid {
                return Err(BAD_ID);
            }
            Ok(Task::Cancel {
                id: id.to_owned(),
                whose,
            })
        }
        Some("add") => {
            let moment = match interaction.option_str("date") {
                Some(text) => Some(date::parse_moment(text).ok_or(BAD_DATE)?),
                None => None,
            };
            let item = match interaction.option_str("pr") {
                Some(text) => Some(item_number(text, repository).ok_or(BAD_ITEM)?),
                None => None,
            };
            if moment.is_none() && item.is_none() {
                return Err(NEEDS_SOMETHING);
            }
            Ok(Task::Add(Request {
                owner,
                channel: channel(interaction).ok_or(NO_CHANNEL)?,
                note: interaction
                    .option_str("note")
                    .map(|note| shorten(note.trim(), NOTE_LIMIT))
                    .filter(|note| !note.is_empty()),
                moment,
                item,
            }))
        }
        _ => Err(crate::commands::UNKNOWN),
    }
}

/// The channel to post in: the one chosen, or the one the command was used in. Only where the
/// person may write themself, so the bot's own rights are never lent to anyone.
fn channel(interaction: &Interaction) -> Option<String> {
    // `otherwise`: the permissions when the channel comes without its own.
    let (id, about, otherwise) = match interaction.option_str("channel") {
        Some(id) => (id, interaction.resolved_channel(id)?, 0),
        None => (
            interaction.channel_id.as_deref()?,
            interaction.channel.as_ref()?,
            interaction.permissions(),
        ),
    };
    let permissions = about
        .get("permissions")
        .and_then(Value::as_str)
        .and_then(|bits| bits.parse::<u64>().ok())
        .unwrap_or(otherwise);
    let thread = about
        .get("type")
        .and_then(Value::as_u64)
        .is_some_and(|kind| THREADS.contains(&kind));
    let needed = VIEW_CHANNEL
        | if thread {
            SEND_MESSAGES_IN_THREADS
        } else {
            SEND_MESSAGES
        };
    let may = permissions & ADMINISTRATOR != 0 || permissions & needed == needed;
    let plain = !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit());
    (may && plain).then(|| id.to_owned())
}

/// The number in `1976`, `#1976` or a link to a pull request or issue of `repository`.
fn item_number(text: &str, repository: &str) -> Option<u64> {
    let text = text
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .trim();
    let digits = match text
        .strip_prefix("https://github.com/")
        .or_else(|| text.strip_prefix("github.com/"))
    {
        Some(path) => {
            let parts: Vec<&str> = path.split(['/', '?', '#']).collect();
            let [owner, name, "pull" | "issues", number, ..] = parts.as_slice() else {
                return None;
            };
            if !format!("{owner}/{name}").eq_ignore_ascii_case(repository) {
                return None;
            }
            *number
        }
        None => text.strip_prefix('#').unwrap_or(text),
    };
    let plain = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
    let number = plain.then(|| digits.parse::<u64>().ok())??;
    (number > 0).then_some(number)
}

impl Request {
    /// The reminder, with its moment decided: the date typed, or else the one coming date the
    /// pull request names, first in its title, then in its description. When it names several
    /// nothing is guessed. An `Err` is what to tell the person.
    pub fn plan(self, id: String, item: Option<Item>, now: u64) -> Result<Reminder, String> {
        let at = match (self.moment, item.as_ref()) {
            (Some(moment), _) => moment,
            (None, Some(item)) => date_of(item, now)?.morning(),
            (None, None) => return Err(NEEDS_SOMETHING.to_owned()),
        };
        if at <= now {
            return Err(PAST.to_owned());
        }
        if at - now > FURTHEST_MS {
            return Err(TOO_FAR.to_owned());
        }
        Ok(Reminder {
            id,
            owner: self.owner,
            channel: self.channel,
            at,
            note: self.note,
            item: item.map(|item| (item.number, shorten(&item.title, 200))),
            failed: 0,
        })
    }
}

fn date_of(item: &Item, now: u64) -> Result<Date, String> {
    let coming = |text: &str| -> Vec<Date> {
        date::dates_in(text)
            .into_iter()
            .filter(|date| date.morning() > now)
            .collect()
    };
    let mut dates = coming(&item.title);
    if dates.is_empty() {
        dates = coming(&item.body);
    }
    match dates.as_slice() {
        [one] => Ok(*one),
        [] => Err(format!(
            "#{} names no coming date. Add one with `date`, such as `2027-01-17`.",
            item.number
        )),
        several => {
            let named: Vec<String> = several
                .iter()
                .take(5)
                .map(|date| format!("`{date}`"))
                .collect();
            Err(format!(
                "#{} names several coming dates: {}. Add the one you want with `date`.",
                item.number,
                named.join(", ")
            ))
        }
    }
}

impl Reminder {
    /// The time as Discord shows it to each reader in their own time zone.
    fn when(&self) -> String {
        let seconds = self.at / 1000;
        format!("<t:{seconds}:F> (<t:{seconds}:R>)")
    }

    /// What it is about: the note, the pull request, or both.
    fn about(&self, repository: &str) -> String {
        let item = self.item.as_ref().map(|(number, title)| {
            format!("{} {title}", reply::issue_link_in(repository, *number))
        });
        match (&self.note, item) {
            (Some(note), Some(item)) => format!("{note}\n{item}"),
            (Some(note), None) => note.clone(),
            (None, Some(item)) => item,
            (None, None) => "you asked to be reminded today.".to_owned(),
        }
    }

    /// Posted in the channel when the reminder is set. It also proves that the bot can write
    /// there, weeks before it has to.
    pub fn announcement(&self, repository: &str) -> String {
        format!(
            "⏰ <@{}> set a reminder for {}: {}",
            self.owner,
            self.when(),
            self.about(repository)
        )
    }

    /// The answer to the person who set it.
    pub fn confirmation(&self) -> String {
        format!(
            "The reminder is set for {} in <#{}>. To remove it: `/remind cancel id:{}`",
            self.when(),
            self.channel,
            self.id
        )
    }

    /// The reminder itself, as the body of the message. It mentions the person who set it and
    /// may notify nobody else, whatever the note or the title says. The nonce makes Discord drop
    /// a second copy if the alarm runs twice.
    pub fn message(&self, repository: &str) -> Value {
        json!({
            "content": shorten(
                &format!("⏰ <@{}> Reminder: {}", self.owner, self.about(repository)),
                CONTENT_LIMIT,
            ),
            "allowed_mentions": { "parse": [], "users": [self.owner] },
            "nonce": self.id,
            "enforce_nonce": true,
        })
    }

    pub fn belongs_to(&self, whose: Option<&str>) -> bool {
        whose.is_none_or(|person| person == self.owner)
    }
}

/// How long to wait after `failed` failed tries: 5 minutes, doubling, at most 6 hours. A
/// reminder is never given up: it waits until it is sent or cancelled.
pub fn retry_ms(failed: u32) -> u64 {
    const FIRST: u64 = 5 * 60 * 1000;
    const LONGEST: u64 = 6 * 60 * 60 * 1000;
    let doublings = failed.saturating_sub(1).min(10);
    (FIRST << doublings).min(LONGEST)
}

/// `/remind list`, soonest first, as many as fit in a message.
pub fn list(mut reminders: Vec<Reminder>, whose: Option<&str>, repository: &str) -> String {
    reminders.retain(|reminder| reminder.belongs_to(whose));
    if reminders.is_empty() {
        return NONE.to_owned();
    }
    reminders.sort_by_key(|reminder| reminder.at);
    let total = reminders.len();
    // Room for the last line.
    let limit = CONTENT_LIMIT - 40;
    let mut out = String::from("**Waiting reminders**");
    for (shown, reminder) in reminders.iter().enumerate() {
        let failed = if reminder.failed > 0 {
            " **(could not be sent yet, trying again)**"
        } else {
            ""
        };
        // A masked link must not be cut in the middle, so the note and the title are.
        let brief = Reminder {
            note: reminder
                .note
                .as_ref()
                .map(|note| shorten(&note.replace('\n', " "), 80)),
            item: reminder
                .item
                .as_ref()
                .map(|(number, title)| (*number, shorten(title, 80))),
            ..reminder.clone()
        };
        let line = format!(
            "\n• `{}` <t:{}:f> <#{}>{failed} {}",
            reminder.id,
            reminder.at / 1000,
            reminder.channel,
            brief.about(repository).replace('\n', " · ")
        );
        if out.chars().count() + line.chars().count() > limit {
            out.push_str(&format!("\n… and {} more.", total - shown));
            break;
        }
        out.push_str(&line);
    }
    out
}

pub fn cancelled(reminder: &Reminder) -> String {
    format!("The reminder for {} is cancelled.", reminder.when())
}

pub fn not_yours() -> &'static str {
    BAD_ID
}

pub fn no_item(number: u64) -> String {
    format!("Suhina's repository has no pull request or issue #{number}.")
}

/// The bot could not write in the channel, so nothing was set.
pub fn cannot_post(channel: &str) -> String {
    format!(
        "Discord did not let me post in <#{channel}>, so no reminder was set. Check that I have \
         View Channel and Send Messages there, then try again."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPO: &str = "suhina-daw/suhina-daw";
    /// 2026-12-27 12:00 UTC.
    const NOW: u64 = 1_798_372_800_000;
    /// 2027-01-17 09:00 in Finland.
    const DUE: u64 = 1_800_169_200_000;
    const TRIAGE: Access = Access {
        home: true,
        staff: true,
        triage: true,
    };
    const STAFF: Access = Access {
        home: true,
        staff: true,
        triage: false,
    };

    /// `/remind <sub>` by user 7 in channel 100, where they may write.
    fn command(sub: &str, options: Value) -> Interaction {
        with_channel(
            sub,
            options,
            json!({ "id": "100", "type": 0, "permissions": "3072" }),
        )
    }

    fn with_channel(sub: &str, options: Value, channel: Value) -> Interaction {
        let body = json!({
            "type": 2, "guild_id": "g", "channel_id": "100", "channel": channel,
            "member": { "user": { "id": "7" }, "roles": [], "permissions": "3072" },
            "data": {
                "name": "remind", "type": 1,
                "options": [{ "name": sub, "type": 1, "options": options }],
                "resolved": { "channels": {
                    "200": { "id": "200", "type": 0, "permissions": "3072" },
                    "300": { "id": "300", "type": 5, "permissions": "1024" },
                    "400": { "id": "400", "type": 11, "permissions": "274877907968" },
                    "500": { "id": "500", "type": 0, "permissions": "8" },
                } },
            },
        });
        Interaction::parse(body.to_string().as_bytes()).unwrap()
    }

    fn option(name: &str, value: &str) -> Value {
        json!({ "name": name, "value": value })
    }

    fn request(options: Value) -> Result<Request, &'static str> {
        match read(&command("add", options), STAFF, REPO)? {
            Task::Add(request) => Ok(request),
            other => panic!("{other:?}"),
        }
    }

    fn item(title: &str, body: &str) -> Item {
        Item {
            number: 1976,
            title: title.to_owned(),
            body: body.to_owned(),
        }
    }

    fn reminder() -> Reminder {
        request(json!([
            option("date", "2027-01-17"),
            option("note", "Check zbus")
        ]))
        .unwrap()
        .plan("ab12".to_owned(), None, NOW)
        .unwrap()
    }

    #[test]
    fn a_date_makes_a_reminder() {
        let reminder = reminder();
        assert_eq!(reminder.at, DUE);
        assert_eq!(reminder.owner, "7");
        assert_eq!(reminder.channel, "100");
        assert_eq!(
            reminder.message(REPO)["content"],
            "⏰ <@7> Reminder: Check zbus"
        );
    }

    #[test]
    fn a_pull_request_gives_the_date_it_names() {
        let link = "https://github.com/suhina-daw/suhina-daw/pull/1976";
        let request = request(json!([option("pr", link)])).unwrap();
        assert_eq!(request.item, Some(1976));
        let title = "Deps: temporarily accept RUSTSEC-2026-0724 and recheck on 2027-01-17";
        let reminder = request
            .clone()
            .plan("a".into(), Some(item(title, "Since 2027-05-05")), NOW)
            .unwrap();
        assert_eq!(reminder.at, DUE);
        assert_eq!(
            reminder.message(REPO)["content"],
            format!("⏰ <@7> Reminder: [#1976](<https://github.com/{REPO}/issues/1976>) {title}")
        );
        // The description, when the title names none that is still to come.
        let body = "Written 2026-12-01.\n**Recheck on January 17, 2027**, or 2027-01-17.";
        let from_body = request
            .plan("a".into(), Some(item("Deps 2026-12-01", body)), NOW)
            .unwrap();
        assert_eq!(from_body.at, DUE);
    }

    #[test]
    fn a_pull_request_without_one_clear_date_asks_for_it() {
        let request = request(json!([option("pr", "#1976")])).unwrap();
        let none = request
            .clone()
            .plan("a".into(), Some(item("Fix", "On 2026-10-17.")), NOW)
            .unwrap_err();
        assert!(none.contains("no coming date"), "{none}");
        let several = request
            .plan(
                "a".into(),
                Some(item("Fix", "2027-01-17, then 2027-02-17")),
                NOW,
            )
            .unwrap_err();
        assert!(several.contains("`2027-01-17`, `2027-02-17`"), "{several}");
    }

    #[test]
    fn a_typed_date_wins_over_the_pull_requests() {
        let both = json!([option("pr", "1976"), option("date", "18.1.2027 09:00")]);
        let reminder = request(both)
            .unwrap()
            .plan("a".into(), Some(item("Recheck on 2027-01-17", "")), NOW)
            .unwrap();
        assert_eq!(reminder.at, DUE + 24 * 60 * 60 * 1000);
    }

    #[test]
    fn refuses_a_time_that_passed_or_is_too_far() {
        for (date, problem) in [("2026-12-27 13:59", PAST), ("2127-01-17", TOO_FAR)] {
            let refused =
                request(json!([option("date", date)]))
                    .unwrap()
                    .plan("a".into(), None, NOW);
            assert_eq!(refused, Err(problem.to_owned()), "{date}");
        }
    }

    #[test]
    fn says_what_is_wrong_with_the_options() {
        assert_eq!(request(json!([])), Err(NEEDS_SOMETHING));
        assert_eq!(request(json!([option("note", "x")])), Err(NEEDS_SOMETHING));
        assert_eq!(request(json!([option("date", "soon")])), Err(BAD_DATE));
        for pr in [
            "https://github.com/other/repo/pull/1",
            "https://github.com/suhina-daw/suhina-daw/wiki/1",
            "https://github.com/suhina-daw/suhina-daw/pull/",
            "https://example.org/suhina-daw/suhina-daw/pull/1",
            "0",
            "-1",
            "../1",
            "99999999999999999999999",
            "",
        ] {
            assert_eq!(request(json!([option("pr", pr)])), Err(BAD_ITEM), "{pr:?}");
        }
    }

    #[test]
    fn reads_every_way_to_name_a_pull_request() {
        for pr in [
            "1976",
            " #1976 ",
            "https://github.com/suhina-daw/suhina-daw/pull/1976/files",
            "<https://github.com/Suhina-DAW/suhina-daw/pull/1976#issuecomment-1>",
            "github.com/suhina-daw/suhina-daw/issues/1976?x=1",
        ] {
            assert_eq!(item_number(pr, REPO), Some(1976), "{pr}");
        }
    }

    #[test]
    fn posts_only_where_the_person_may_write() {
        let to = |id: &str| {
            request(json!([option("date", "2027-01-17"), option("channel", id)]))
                .map(|request| request.channel)
        };
        assert_eq!(to("200"), Ok("200".to_owned()));
        assert_eq!(to("300"), Err(NO_CHANNEL), "read only");
        assert_eq!(to("400"), Ok("400".to_owned()), "a thread");
        assert_eq!(to("500"), Ok("500".to_owned()), "an administrator");
        assert_eq!(to("600"), Err(NO_CHANNEL), "not resolved");

        let date = json!([option("date", "2027-01-17")]);
        for (here, may) in [
            // Without its own permissions the channel has the member's.
            (json!({ "id": "100", "type": 0 }), true),
            (json!({ "id": "100", "type": 11 }), false),
            (
                json!({ "id": "100", "type": 0, "permissions": "1024" }),
                false,
            ),
        ] {
            let answer = read(
                &with_channel("add", date.clone(), here.clone()),
                STAFF,
                REPO,
            );
            assert_eq!(answer.is_ok(), may, "{here}");
        }
    }

    #[test]
    fn a_reminder_notifies_only_who_set_it() {
        let options = json!([
            option("date", "2027-01-17"),
            option("note", "@everyone <@8>")
        ]);
        let body = request(options)
            .unwrap()
            .plan("ab12".into(), None, NOW)
            .unwrap()
            .message(REPO);
        assert_eq!(
            body["allowed_mentions"],
            json!({ "parse": [], "users": ["7"] })
        );
        assert_eq!(body["nonce"], "ab12");
        assert_eq!(body["enforce_nonce"], true);
    }

    #[test]
    fn triagers_handle_everyones_reminders_and_others_their_own() {
        let mine = Some("7".to_owned());
        let list = command("list", json!([]));
        assert_eq!(
            read(&list, STAFF, REPO),
            Ok(Task::List {
                whose: mine.clone()
            })
        );
        assert_eq!(read(&list, TRIAGE, REPO), Ok(Task::List { whose: None }));
        let cancel = command("cancel", json!([option("id", " ab12 ")]));
        assert_eq!(
            read(&cancel, STAFF, REPO),
            Ok(Task::Cancel {
                id: "ab12".into(),
                whose: mine
            })
        );
        for id in ["", "draft:1", "zz", "aaaaaaaaaaaaaaaaaaaaaaaaaa"] {
            let cancel = command("cancel", json!([option("id", id)]));
            assert_eq!(read(&cancel, STAFF, REPO), Err(BAD_ID), "{id:?}");
        }
        assert!(reminder().belongs_to(None));
        assert!(reminder().belongs_to(Some("7")));
        assert!(!reminder().belongs_to(Some("8")));
    }

    #[test]
    fn lists_the_soonest_first_within_discords_limit() {
        let later = Reminder {
            id: "cd34".into(),
            at: DUE + 1000,
            failed: 2,
            ..reminder()
        };
        let other = Reminder {
            owner: "8".into(),
            ..reminder()
        };
        let text = list(vec![later, reminder(), other], Some("7"), REPO);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text}");
        assert!(lines[1].contains("`ab12`") && lines[1].contains("Check zbus"));
        assert!(lines[2].contains("`cd34`") && lines[2].contains("could not be sent"));

        assert_eq!(list(vec![reminder()], Some("9"), REPO), NONE);

        let long = Reminder {
            note: Some("å".repeat(NOTE_LIMIT)),
            item: Some((1976, "t".repeat(200))),
            ..reminder()
        };
        let text = list(vec![long; MOST], None, REPO);
        assert!(text.chars().count() <= CONTENT_LIMIT);
        let shown = text.lines().filter(|line| line.starts_with('•')).count();
        assert!(text.ends_with(&format!("… and {} more.", MOST - shown)));
    }

    #[test]
    fn waits_longer_after_each_failure() {
        let minutes: Vec<u64> = (1..=9).map(|failed| retry_ms(failed) / 60_000).collect();
        assert_eq!(minutes, [5, 10, 20, 40, 80, 160, 320, 360, 360]);
        assert_eq!(retry_ms(u32::MAX), retry_ms(9));
    }

    #[test]
    fn survives_storage() {
        let stored = serde_json::to_string(&reminder()).unwrap();
        assert_eq!(
            serde_json::from_str::<Reminder>(&stored).unwrap(),
            reminder()
        );
    }
}

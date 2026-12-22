//! Alerts Ratspeak Core posts for an app that cannot post its own: on
//! iPhone and iPad only the packet tunnel runs while the app is away. An app
//! registers its texts and links; [`decide`] turns the host's events into
//! posts and withdrawals, and the installed [`AlertSink`] shows them. Desktop
//! and Android hosts install none, so nothing posts there. An app that
//! registers a plural has one message alert that counts the messages since
//! the person last saw them; the count lives here, with
//! what is posted, so it outlasts the app's suspension. Channels and games
//! are counted so too, per room and per game.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use ratspeak_api::Event;
use ratspeak_api::attention::Attention;
use ratspeak_api::events::{
    self, ClientAlertsChanged, ConversationMuted, DesktopNotificationsUpdated, HardwareLocked,
    IdentitySwitching, VoiceCallUpdate,
};
use ratspeak_api::settings::NotificationPreview;
use ratspeak_api::system::{CallAlert, ClientAlertApp, ClientAlerts, CountedAlert, MessageAlert};
use ratspeak_api::voice::{CallEvent, CallOutcome, CallUpdate};
use ratspeak_ipc::EventEnvelope;
use ratspeak_ipc::events::{MESSENGER_VISIBLE_EVENT, MessengerVisible};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::state::AppState;

/// Where registrations are kept, by app.
const SETTING: &str = "client_alerts.v1";
const MAX_TEXT: usize = 256;
const MAX_LINK: usize = 512;
const MAX_SOUND: usize = 64;
/// The longest caller's name a link or a missed call's title carries.
const MAX_NAME_CHARS: usize = 64;
/// Posted alerts the host keeps track of to withdraw; the oldest go first.
const MAX_POSTED: usize = 256;
const MESSENGER: &str = "messenger";
/// Schemes a link may not use: only an app's own custom scheme opens it.
const RESERVED_SCHEMES: &[&str] = &[
    "about",
    "app-settings",
    "blob",
    "data",
    "facetime",
    "facetime-audio",
    "file",
    "ftp",
    "http",
    "https",
    "itms-apps",
    "itms-services",
    "javascript",
    "mailto",
    "prefs",
    "shortcuts",
    "sms",
    "tel",
    "vbscript",
    "ws",
    "wss",
];

/// What one app registered.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registration {
    /// The app's name, every alert's title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<MessageAlert>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call: Option<CallAlert>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<CountedAlert>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game: Option<CountedAlert>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertKind {
    Message,
    Channel,
    Game,
    Call,
    /// In place of a call alert whose call rang out; shown as a message is.
    Missed,
}

/// One alert to show. Ids stay the same per conversation and per call, so a
/// later alert replaces the one before it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ClientAlert {
    pub id: String,
    /// The app it opens, as `app_route` names it.
    pub app: String,
    /// The app's name, when it registered one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    /// Its title in place of the app's name: a missed call's caller.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub kind: AlertKind,
    pub text: String,
    /// A call's second line, under `text`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    pub tap: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    pub decline: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sound: Option<String>,
    /// A missed call's Call back and Message links.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_back: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Shows and withdraws alerts. Both are called under the host's alert lock:
/// return at once and never call back into the host.
pub trait AlertSink: Send + Sync {
    fn post(&self, alert: &ClientAlert);
    fn withdraw(&self, ids: &[String]);
}

/// What a posted alert is about, to withdraw it when that changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Posted {
    pub app: String,
    pub about: About,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum About {
    Conversation {
        source: String,
    },
    /// An app's one counted message alert: how many arrived since the person
    /// last saw them, the newest's conversation, and whether more than one
    /// conversation is in the count.
    Messages {
        count: u32,
        source: String,
        thread: String,
        many: bool,
    },
    /// A ringing call, who calls and their name (empty when the host has none).
    Call {
        link_id: String,
        from: String,
        name: String,
    },
    Missed {
        link_id: String,
    },
    /// An app's counted alert for a room (`key` its hub and room) or a game
    /// (its session), or, under Previews' Neither, for all of them.
    Counted {
        of: Counted,
        count: u32,
        key: String,
        many: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Counted {
    Channel,
    Game,
}

impl About {
    /// Counted since the person last saw it: what a tap, a swipe or the app
    /// attaching starts over.
    fn counts(&self) -> bool {
        matches!(self, Self::Messages { .. } | Self::Counted { .. })
    }
}

/// What holds when something happens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Conditions {
    pub notifications_on: bool,
    pub messenger_visible: bool,
    /// The app is locked: an alert says only that something came.
    pub locked: bool,
}

impl Conditions {
    fn preview(&self, registered: Option<NotificationPreview>) -> NotificationPreview {
        if self.locked {
            NotificationPreview::Neither
        } else {
            registered.unwrap_or_default()
        }
    }

    /// An app's alert posts only while notifications are on and none of its
    /// windows is on screen.
    fn may_post(&self, app: &str) -> bool {
        self.notifications_on && !(app == MESSENGER && self.messenger_visible)
    }
}

/// What may post or withdraw.
#[derive(Clone, Copy, Debug)]
pub enum Happening<'a> {
    Attention(&'a Attention),
    /// A call stopped ringing: answered, declined, or ended another way.
    CallSettled {
        link_id: &'a str,
    },
    /// A call rang out, neither answered nor declined.
    CallMissed {
        link_id: &'a str,
    },
    /// One of the app's windows came on screen.
    Shown {
        app: &'a str,
    },
    /// One of the app's windows attached to the host.
    Attached {
        app: &'a str,
    },
    /// The person tapped the alert or swiped it away.
    Seen {
        alert_id: &'a str,
    },
    /// A conversation was muted.
    Muted {
        source: &'a str,
    },
    NotificationsOff,
    /// An identity switch began, or the identity locked.
    IdentityGone,
    Unregistered {
        app: &'a str,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Post(Box<ClientAlert>, Posted),
    Withdraw(Vec<String>),
}

/// What `happening` posts or withdraws, given what is registered, what is
/// posted and what holds now.
pub fn decide(
    registrations: &BTreeMap<String, Registration>,
    posted: &BTreeMap<String, Posted>,
    now: Conditions,
    happening: Happening<'_>,
) -> Vec<Action> {
    let withdraw = |keep: &dyn Fn(&Posted) -> bool| {
        let ids: Vec<String> = posted
            .iter()
            .filter(|(_, posted)| !keep(posted))
            .map(|(id, _)| id.clone())
            .collect();
        if ids.is_empty() {
            Vec::new()
        } else {
            vec![Action::Withdraw(ids)]
        }
    };
    match happening {
        Happening::Attention(Attention::Message {
            source,
            thread,
            muted,
            name,
            conversation,
            text,
            attachment,
            renderer,
        }) => registrations
            .iter()
            .filter(|(app, _)| !muted && now.may_post(app))
            .filter_map(|(app, registration)| {
                let alert = registration.message.as_ref()?;
                let tap = fill(
                    &alert.tap,
                    &[("source", source.as_str()), ("thread", thread.as_str())],
                );
                if let Some(plural) = &alert.plural {
                    // Only the level lets a name or the text on the alert.
                    let level = match now.preview(alert.preview) {
                        NotificationPreview::Neither => Level::Neither,
                        level => {
                            let sender = caller_name(&match conversation {
                                Some(conversation) => format!("{name} · {conversation}"),
                                None => name.clone(),
                            });
                            let title = alert
                                .title
                                .as_deref()
                                .filter(|_| !sender.is_empty())
                                .map(|title| fill(title, &[("name", sender.as_str())]));
                            if level == NotificationPreview::NameOnly {
                                Level::NameOnly { title }
                            } else {
                                Level::NameAndMessage {
                                    title,
                                    text: ratspeak_common::message_preview::message_body(
                                        text,
                                        *renderer,
                                        *attachment,
                                    ),
                                }
                            }
                        }
                    };
                    return Some(counted_message(
                        app,
                        registration,
                        alert,
                        plural,
                        posted,
                        (source, thread),
                        tap,
                        level,
                    ));
                }
                let id = if thread.is_empty() {
                    format!("{app}.message.{source}")
                } else {
                    format!("{app}.message.{source}.{thread}")
                };
                Some(Action::Post(
                    Box::new(ClientAlert {
                        id,
                        app: app.clone(),
                        app_name: registration.app_name.clone(),
                        title: None,
                        kind: AlertKind::Message,
                        text: alert.text.clone(),
                        hint: None,
                        tap,
                        answer: None,
                        decline: false,
                        sound: None,
                        call_back: None,
                        message: None,
                    }),
                    Posted {
                        app: app.clone(),
                        about: About::Conversation {
                            source: source.clone(),
                        },
                    },
                ))
            })
            .collect(),
        Happening::Attention(Attention::Call {
            link_id,
            from,
            name,
        }) => registrations
            .iter()
            .filter(|(app, _)| now.may_post(app))
            // A ringing call's alert rings once and stays until the call stops ringing.
            .filter(|(app, _)| !posted.contains_key(&format!("{app}.call.{link_id}")))
            .filter_map(|(app, registration)| {
                let alert = registration.call.as_ref()?;
                let caller = caller_name(name);
                let encoded = percent_encode(&caller);
                let links = [
                    ("call", link_id.as_str()),
                    ("source", from.as_str()),
                    ("name", encoded.as_str()),
                ];
                Some(Action::Post(
                    Box::new(ClientAlert {
                        id: format!("{app}.call.{link_id}"),
                        app: app.clone(),
                        app_name: registration.app_name.clone(),
                        title: None,
                        kind: AlertKind::Call,
                        text: fill(&alert.text, &[("name", name.as_str())]),
                        hint: alert.hint.clone(),
                        tap: fill(&alert.tap, &links),
                        answer: alert.answer.as_deref().map(|answer| fill(answer, &links)),
                        decline: alert.decline,
                        sound: alert.sound.clone(),
                        call_back: None,
                        message: None,
                    }),
                    Posted {
                        app: app.clone(),
                        about: About::Call {
                            link_id: link_id.clone(),
                            from: from.clone(),
                            name: caller,
                        },
                    },
                ))
            })
            .collect(),
        Happening::Attention(Attention::Channel {
            hub,
            room,
            nickname,
            notice,
            text,
            mentioned,
        }) => {
            let poster = caller_name(nickname.as_deref().unwrap_or_default());
            let room_name = caller_name(room);
            let room_hex: String = room.bytes().map(|byte| format!("{byte:02x}")).collect();
            let topic = Topic {
                of: Counted::Channel,
                key: format!("{hub}.{room_hex}"),
                links: vec![("hub", hub.clone()), ("room", room_hex)],
                names: vec![("name", poster.clone()), ("room", room_name)],
                // A hub's own notice has no one to name.
                named: !poster.is_empty() && !notice,
                mention: *mentioned,
                text: Some(text.as_str()),
            };
            registrations
                .iter()
                .filter(|(app, _)| now.may_post(app))
                .filter_map(|(app, registration)| {
                    let alert = registration.channel.as_ref()?;
                    Some(counted_other(
                        app,
                        registration,
                        alert,
                        posted,
                        now.preview(alert.preview),
                        &topic,
                    ))
                })
                .collect()
        }
        Happening::Attention(Attention::Game {
            session_id,
            game,
            name,
            command,
            new_session,
            ..
        }) => {
            let player = caller_name(name);
            let topic = Topic {
                of: Counted::Game,
                key: session_id.clone(),
                links: vec![("session", session_id.clone())],
                names: vec![("name", player.clone()), ("game", caller_name(game))],
                named: !player.is_empty(),
                mention: *new_session
                    || command.eq_ignore_ascii_case("challenge")
                    || command.eq_ignore_ascii_case("invite"),
                text: None,
            };
            registrations
                .iter()
                .filter(|(app, _)| now.may_post(app))
                .filter_map(|(app, registration)| {
                    let alert = registration.game.as_ref()?;
                    Some(counted_other(
                        app,
                        registration,
                        alert,
                        posted,
                        now.preview(alert.preview),
                        &topic,
                    ))
                })
                .collect()
        }
        Happening::CallSettled { link_id } => withdraw(
            &|posted| !matches!(&posted.about, About::Call { link_id: call, .. } if call == link_id),
        ),
        Happening::CallMissed { link_id } => {
            let mut actions = withdraw(
                &|posted| !matches!(&posted.about, About::Call { link_id: call, .. } if call == link_id),
            );
            // Each ringing alert gives way to its app's missed one.
            for posted in posted.values() {
                let About::Call {
                    link_id: call,
                    from,
                    name,
                } = &posted.about
                else {
                    continue;
                };
                let registration = registrations.get(&posted.app);
                let missed = registration
                    .and_then(|registration| registration.call.as_ref())
                    .and_then(|call| call.missed.as_ref());
                let Some(missed) = missed.filter(|_| call == link_id && now.may_post(&posted.app))
                else {
                    continue;
                };
                let links = [("call", link_id), ("source", from.as_str())];
                // Named by its registered title, or by the app when the host has no name.
                let title = missed
                    .title
                    .as_deref()
                    .filter(|title| !name.is_empty() || !title.contains("{name}"))
                    .map(|title| fill(title, &[("name", name.as_str())]));
                actions.push(Action::Post(
                    Box::new(ClientAlert {
                        id: format!("{}.missed.{link_id}", posted.app),
                        app: posted.app.clone(),
                        app_name: registration
                            .and_then(|registration| registration.app_name.clone()),
                        title,
                        kind: AlertKind::Missed,
                        text: missed.text.clone(),
                        hint: None,
                        tap: fill(&missed.tap, &links),
                        answer: None,
                        decline: false,
                        sound: None,
                        call_back: missed.call_back.as_deref().map(|link| fill(link, &links)),
                        message: missed.message.as_deref().map(|link| fill(link, &links)),
                    }),
                    Posted {
                        app: posted.app.clone(),
                        about: About::Missed {
                            link_id: link_id.to_owned(),
                        },
                    },
                ));
            }
            actions
        }
        Happening::Shown { app } | Happening::Unregistered { app } => {
            withdraw(&|posted| posted.app != app)
        }
        Happening::Attached { app } => {
            withdraw(&|posted| !(posted.app == app && posted.about.counts()))
        }
        Happening::Seen { alert_id } => {
            let seen = posted
                .get(alert_id)
                .is_some_and(|posted| posted.about.counts());
            if seen {
                vec![Action::Withdraw(vec![alert_id.to_owned()])]
            } else {
                Vec::new()
            }
        }
        Happening::Muted { source } => withdraw(&|posted| match &posted.about {
            About::Conversation { source: from } => from != source,
            About::Messages {
                source: from, many, ..
            } => *many || from != source,
            About::Call { .. } | About::Missed { .. } | About::Counted { .. } => true,
        }),
        Happening::NotificationsOff | Happening::IdentityGone => withdraw(&|_| false),
    }
}

/// An app's one message alert, counting up from the one it replaces: its text
/// the singular for one, the plural with the count for more, and its tap the
/// newest message's conversation, or `tap_many` once more than one is in it.
/// What a counted registration's level shows of a message.
enum Level {
    /// One alert for every conversation, the app's name over the count.
    Neither,
    /// One counted alert per conversation, the sender in its title.
    NameOnly { title: Option<String> },
    /// One per conversation, the sender in its title and the text below.
    NameAndMessage { title: Option<String>, text: String },
}

#[allow(clippy::too_many_arguments)]
fn counted_message(
    app: &str,
    registration: &Registration,
    alert: &MessageAlert,
    plural: &str,
    posted: &BTreeMap<String, Posted>,
    (source, thread): (&String, &String),
    tap: String,
    level: Level,
) -> Action {
    let conversation = if thread.is_empty() {
        format!("{app}.messages.{source}")
    } else {
        format!("{app}.messages.{source}.{thread}")
    };
    let (id, title, preview) = match level {
        Level::Neither => (format!("{app}.messages"), None, None),
        Level::NameOnly { title } => (conversation, title, None),
        Level::NameAndMessage { title, text } => (conversation, title, Some(text)),
    };
    let (count, many) = match posted.get(&id).map(|posted| &posted.about) {
        Some(About::Messages {
            count,
            source: last_source,
            thread: last_thread,
            many,
        }) => (
            count.saturating_add(1),
            *many || last_source != source || last_thread != thread,
        ),
        _ => (1, false),
    };
    let text = match preview {
        Some(text) => text,
        None if count == 1 => alert.text.clone(),
        None => fill(plural, &[("count", &count.to_string())]),
    };
    let tap = match &alert.tap_many {
        Some(list) if many => list.clone(),
        _ => tap,
    };
    Action::Post(
        Box::new(ClientAlert {
            id,
            app: app.to_owned(),
            app_name: registration.app_name.clone(),
            title,
            kind: AlertKind::Message,
            text,
            hint: None,
            tap,
            answer: None,
            decline: false,
            sound: None,
            call_back: None,
            message: None,
        }),
        Posted {
            app: app.to_owned(),
            about: About::Messages {
                count,
                source: source.clone(),
                thread: thread.clone(),
                many,
            },
        },
    )
}

/// A room's post or a game's action, as [`counted_other`] counts it.
struct Topic<'a> {
    of: Counted,
    /// Which room or game; its alert's id under the named levels.
    key: String,
    /// What its links may name, filled in as they are.
    links: Vec<(&'static str, String)>,
    /// What its titles may name.
    names: Vec<(&'static str, String)>,
    /// Someone to name; otherwise the app's name titles it.
    named: bool,
    /// A mention, or a challenge: titled `mention` when registered.
    mention: bool,
    /// The post's own text, for Name and message.
    text: Option<&'a str>,
}

/// An app's counted alert for a room or a game, as [`counted_message`] is for
/// messages: one across them all under Neither, else one per room or game.
fn counted_other(
    app: &str,
    registration: &Registration,
    alert: &CountedAlert,
    posted: &BTreeMap<String, Posted>,
    preview: NotificationPreview,
    topic: &Topic<'_>,
) -> Action {
    let kind = match topic.of {
        Counted::Channel => "channel",
        Counted::Game => "game",
    };
    let id = match preview {
        NotificationPreview::Neither => format!("{app}.{kind}s"),
        _ => format!("{app}.{kind}.{}", topic.key),
    };
    let (count, many) = match posted.get(&id).map(|posted| &posted.about) {
        Some(About::Counted {
            count, key, many, ..
        }) => (count.saturating_add(1), *many || *key != topic.key),
        _ => (1, false),
    };
    let names: Vec<(&str, &str)> = topic
        .names
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .collect();
    let title = (preview != NotificationPreview::Neither && topic.named)
        .then(|| {
            let template = alert
                .mention
                .as_ref()
                .filter(|_| topic.mention)
                .or(alert.title.as_ref())?;
            Some(fill(template, &names))
        })
        .flatten();
    let counted = if count == 1 {
        alert.text.clone()
    } else {
        fill(&alert.plural, &[("count", &count.to_string())])
    };
    let text = match (preview, topic.text) {
        (NotificationPreview::NameAndMessage, Some(text)) => alert_text(text).unwrap_or(counted),
        _ => counted,
    };
    let links: Vec<(&str, &str)> = topic
        .links
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .collect();
    let tap = match &alert.tap_many {
        Some(list) if many => list.clone(),
        _ => fill(&alert.tap, &links),
    };
    Action::Post(
        Box::new(ClientAlert {
            id,
            app: app.to_owned(),
            app_name: registration.app_name.clone(),
            title,
            kind: match topic.of {
                Counted::Channel => AlertKind::Channel,
                Counted::Game => AlertKind::Game,
            },
            text,
            hint: None,
            tap,
            answer: None,
            decline: false,
            sound: None,
            call_back: None,
            message: None,
        }),
        Posted {
            app: app.to_owned(),
            about: About::Counted {
                of: topic.of,
                count,
                key: topic.key.clone(),
                many,
            },
        },
    )
}

/// A post's text on one line, without control characters, at most 256
/// bytes; none when nothing is left.
fn alert_text(value: &str) -> Option<String> {
    let line = value
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut text = String::new();
    for ch in line.chars() {
        if text.len() + ch.len_utf8() > MAX_TEXT {
            break;
        }
        text.push(ch);
    }
    (!text.is_empty()).then_some(text)
}

/// A caller's name as an alert may carry it: trimmed, at most 64
/// characters, and none with control characters.
fn caller_name(name: &str) -> String {
    let name = name.trim();
    if name.chars().any(char::is_control) {
        return String::new();
    }
    name.chars().take(MAX_NAME_CHARS).collect()
}

/// RFC 3986: everything but the unreserved characters, as UTF-8 bytes.
fn percent_encode(value: &str) -> String {
    value.bytes().fold(String::new(), |mut out, byte| {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
        out
    })
}

/// `template` with each `{name}` it names replaced, in one pass, so a value
/// that itself reads like a placeholder stays as it is.
fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let value = after.find('}').and_then(|close| {
            let name = &after[..close];
            values
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value, close))
        });
        match value {
            Some((value, close)) => {
                out.push_str(value);
                rest = &after[close + 1..];
            }
            None => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Why `registration` cannot be kept, if it cannot.
pub fn validate(registration: &Registration) -> Result<(), String> {
    if let Some(name) = &registration.app_name {
        text(name, &[], "An app's name")?;
    }
    if let Some(message) = &registration.message {
        text(&message.text, &[], "A message alert's text")?;
        link(
            &message.tap,
            &["source", "thread"],
            "A message alert's tap link",
        )?;
        if let Some(plural) = &message.plural {
            text(plural, &["count"], "A message alert's plural")?;
        }
        if let Some(title) = &message.title {
            text(title, &["name"], "A message alert's title")?;
        }
        if let Some(list) = &message.tap_many {
            link(
                list,
                &[],
                "A message alert's link for several conversations",
            )?;
        }
    }
    if let Some(channel) = &registration.channel {
        counted(
            channel,
            &["hub", "room"],
            &["name", "room"],
            "A channel alert",
        )?;
    }
    if let Some(game) = &registration.game {
        counted(game, &["session"], &["name", "game"], "A game alert")?;
    }
    if let Some(call) = &registration.call {
        text(&call.text, &["name"], "A call alert's text")?;
        if let Some(hint) = &call.hint {
            text(hint, &[], "A call alert's hint")?;
        }
        link(
            &call.tap,
            &["call", "source", "name"],
            "A call alert's tap link",
        )?;
        if let Some(answer) = &call.answer {
            link(
                answer,
                &["call", "source", "name"],
                "A call alert's answer link",
            )?;
        }
        if let Some(sound) = &call.sound {
            sound_name(sound)?;
        }
        if let Some(missed) = &call.missed {
            text(&missed.text, &[], "A missed call alert's text")?;
            link(
                &missed.tap,
                &["call", "source"],
                "A missed call alert's tap link",
            )?;
            if let Some(title) = &missed.title {
                text(title, &["name"], "A missed call alert's title")?;
            }
            if let Some(call_back) = &missed.call_back {
                link(
                    call_back,
                    &["source"],
                    "A missed call alert's Call back link",
                )?;
            }
            if let Some(message) = &missed.message {
                link(message, &["source"], "A missed call alert's Message link")?;
            }
        }
    }
    Ok(())
}

fn counted(
    alert: &CountedAlert,
    links: &[&str],
    titles: &[&str],
    what: &str,
) -> Result<(), String> {
    text(&alert.text, &[], &format!("{what}'s text"))?;
    text(&alert.plural, &["count"], &format!("{what}'s plural"))?;
    link(&alert.tap, links, &format!("{what}'s tap link"))?;
    if let Some(list) = &alert.tap_many {
        link(list, &[], &format!("{what}'s link for several"))?;
    }
    if let Some(title) = &alert.title {
        text(title, titles, &format!("{what}'s title"))?;
    }
    if let Some(mention) = &alert.mention {
        text(mention, titles, &format!("{what}'s mention title"))?;
    }
    Ok(())
}

fn text(value: &str, allowed: &[&str], what: &str) -> Result<(), String> {
    if value.trim().is_empty() || value.len() > MAX_TEXT {
        return Err(format!("{what} must have 1 to {MAX_TEXT} bytes."));
    }
    if value.chars().any(char::is_control) {
        return Err(format!("{what} may not hold control characters."));
    }
    placeholders(value, allowed, what)
}

fn link(value: &str, allowed: &[&str], what: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > MAX_LINK {
        return Err(format!("{what} must have 1 to {MAX_LINK} bytes."));
    }
    if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!("{what} may not hold spaces or control characters."));
    }
    let scheme = value.split_once(':').map_or("", |(scheme, _)| scheme);
    let well_formed = scheme
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_lowercase())
        && scheme
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "+.-".contains(c));
    if !well_formed || RESERVED_SCHEMES.contains(&scheme) {
        return Err(format!("{what} must use the app's own scheme."));
    }
    placeholders(value, allowed, what)
}

fn placeholders(value: &str, allowed: &[&str], what: &str) -> Result<(), String> {
    let mut rest = value;
    while let Some(brace) = rest.find(['{', '}']) {
        let after = &rest[brace + 1..];
        let close = after
            .find('}')
            .filter(|_| rest[brace..].starts_with('{'))
            .ok_or_else(|| format!("{what} has an unmatched brace."))?;
        let name = &after[..close];
        if !allowed.contains(&name) {
            return Err(if allowed.is_empty() {
                format!("{what} takes no placeholders.")
            } else {
                format!("{what} may name only {{{}}}.", allowed.join("}, {"))
            });
        }
        rest = &after[close + 1..];
    }
    Ok(())
}

fn sound_name(value: &str) -> Result<(), String> {
    let plain = !value.is_empty()
        && value.len() <= MAX_SOUND
        && !value.starts_with('.')
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
    let extension = value
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase());
    if plain && matches!(extension.as_deref(), Some("caf" | "aiff" | "aif" | "wav")) {
        Ok(())
    } else {
        Err("A call alert's sound must be a .caf, .aiff or .wav file name.".into())
    }
}

/// The host's registrations and the alerts it posted through its sink.
pub struct ClientAlertsHub {
    state: Weak<AppState>,
    sink: Option<Arc<dyn AlertSink>>,
    inner: Mutex<Inner>,
    /// Changes are saved in the order they are made.
    saving: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct Inner {
    registrations: BTreeMap<String, Registration>,
    posted: BTreeMap<String, Posted>,
    /// In the order posted, for dropping the oldest past `MAX_POSTED`.
    order: Vec<String>,
    messenger_visible: bool,
}

impl ClientAlertsHub {
    pub(crate) fn new(state: &Arc<AppState>, sink: Option<Arc<dyn AlertSink>>) -> Arc<Self> {
        let registrations = crate::db::get_setting(&state.db, SETTING)
            .and_then(|saved| serde_json::from_str(&saved).ok())
            .unwrap_or_default();
        Arc::new(Self {
            state: Arc::downgrade(state),
            sink,
            inner: Mutex::new(Inner {
                registrations,
                ..Inner::default()
            }),
            saving: tokio::sync::Mutex::new(()),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// What every app registered.
    pub fn registrations(&self) -> ClientAlerts {
        snapshot(&self.lock().registrations)
    }

    /// Replace `app`'s registration (`None` removes it), once saved.
    pub(crate) async fn set(
        &self,
        app: &str,
        registration: Option<Registration>,
    ) -> Result<(), String> {
        if let Some(registration) = &registration {
            validate(registration)?;
        }
        let state = self.state.upgrade().ok_or("the host is stopping")?;
        let _saving = self.saving.lock().await;
        let mut next = self.lock().registrations.clone();
        match registration {
            Some(registration) => next.insert(app.to_owned(), registration),
            None => next.remove(app),
        };
        let saved = serde_json::to_string(&next).map_err(|error| error.to_string())?;
        let pool = state.db.clone();
        tokio::task::spawn_blocking(move || crate::db::try_set_setting(&pool, SETTING, &saved))
            .await
            .map_err(|_| "the save task panicked".to_owned())?
            .map_err(|error| format!("Could not save the alerts: {error}"))?;
        let changed = {
            let mut inner = self.lock();
            let removed = !next.contains_key(app);
            inner.registrations = next;
            if removed {
                self.apply(&mut inner, Happening::Unregistered { app });
            }
            snapshot(&inner.registrations)
        };
        state.emit::<ClientAlertsChanged>(&changed);
        Ok(())
    }

    /// The ringing call `alert_id` is about, while that alert is posted.
    pub(crate) fn posted_call(&self, alert_id: &str) -> Option<String> {
        match &self.lock().posted.get(alert_id)?.about {
            About::Call { link_id, .. } => Some(link_id.clone()),
            About::Conversation { .. }
            | About::Missed { .. }
            | About::Messages { .. }
            | About::Counted { .. } => None,
        }
    }

    /// The person tapped `alert_id` or swiped it away: a counted message alert
    /// goes, and its count starts over. Whether it was one.
    pub(crate) fn seen(&self, alert_id: &str) -> bool {
        let mut inner = self.lock();
        let counted = inner
            .posted
            .get(alert_id)
            .is_some_and(|posted| posted.about.counts());
        self.apply(&mut inner, Happening::Seen { alert_id });
        counted
    }

    /// One of `app`'s windows attached: its counted message alert goes.
    pub(crate) fn attached(&self, app: &str) {
        let mut inner = self.lock();
        self.apply(&mut inner, Happening::Attached { app });
    }

    /// Withdraw the alerts for `link_id`'s call.
    pub(crate) fn settle_call(&self, link_id: &str) {
        let mut inner = self.lock();
        self.apply(&mut inner, Happening::CallSettled { link_id });
    }

    /// Follow an event the host emitted; only a host with a sink acts on it.
    pub(crate) fn observe(&self, event: &EventEnvelope) {
        if self.sink.is_none() {
            return;
        }
        let payload = &event.payload;
        let mut inner = self.lock();
        match event.name.as_str() {
            events::Attention::NAME => {
                if let Ok(attention) = Attention::deserialize(payload) {
                    self.apply(&mut inner, Happening::Attention(&attention));
                }
            }
            VoiceCallUpdate::NAME => {
                if let Some((link_id, rang_out)) = settled_call(payload) {
                    // How it ended is noted as its last event goes out.
                    let missed = rang_out
                        && self
                            .state
                            .upgrade()
                            .and_then(|state| state.take_call_outcome(&link_id))
                            == Some(CallOutcome::Missed);
                    let link_id = link_id.as_str();
                    self.apply(
                        &mut inner,
                        if missed {
                            Happening::CallMissed { link_id }
                        } else {
                            Happening::CallSettled { link_id }
                        },
                    );
                }
            }
            MESSENGER_VISIBLE_EVENT => {
                if let Ok(seen) = MessengerVisible::deserialize(payload) {
                    inner.messenger_visible = seen.visible;
                    if seen.visible {
                        self.apply(&mut inner, Happening::Shown { app: MESSENGER });
                    }
                }
            }
            IdentitySwitching::NAME | HardwareLocked::NAME => {
                self.apply(&mut inner, Happening::IdentityGone);
            }
            DesktopNotificationsUpdated::NAME if payload["enabled"] == false => {
                self.apply(&mut inner, Happening::NotificationsOff);
            }
            ConversationMuted::NAME if payload["muted"] == true => {
                if let Some(source) = payload["hash"].as_str() {
                    self.apply(&mut inner, Happening::Muted { source });
                }
            }
            _ => {}
        }
    }

    /// Run [`decide`] and hand its actions to the sink.
    fn apply(&self, inner: &mut Inner, happening: Happening<'_>) {
        let Some(sink) = &self.sink else {
            return;
        };
        let state = self.state.upgrade();
        let now = Conditions {
            notifications_on: state
                .as_ref()
                .is_some_and(|state| state.native_notifications_enabled()),
            messenger_visible: inner.messenger_visible,
            locked: state.is_some_and(|state| state.app_lock_due()),
        };
        for action in decide(&inner.registrations, &inner.posted, now, happening) {
            match action {
                Action::Post(alert, posted) => {
                    inner.order.retain(|id| *id != alert.id);
                    inner.order.push(alert.id.clone());
                    inner.posted.insert(alert.id.clone(), posted);
                    if inner.order.len() > MAX_POSTED {
                        let oldest = inner.order.remove(0);
                        inner.posted.remove(&oldest);
                    }
                    sink.post(&alert);
                }
                Action::Withdraw(ids) => {
                    for id in &ids {
                        inner.posted.remove(id);
                    }
                    inner.order.retain(|id| !ids.contains(id));
                    sink.withdraw(&ids);
                }
            }
        }
    }
}

/// The call a `voice_call_update` says stopped ringing, and whether it ended
/// (true) rather than being answered.
fn settled_call(payload: &Value) -> Option<(String, bool)> {
    match CallUpdate::deserialize(payload).ok()? {
        CallUpdate::Event(CallEvent::Terminated { link_id, .. }) => Some((link_id, true)),
        CallUpdate::Snapshot(snapshot) => snapshot
            .active_call
            .filter(|call| call.answered || call.status == "established")
            .map(|call| (call.link_id, false)),
        CallUpdate::Event(_) => None,
    }
}

fn snapshot(registrations: &BTreeMap<String, Registration>) -> ClientAlerts {
    ClientAlerts {
        apps: registrations
            .iter()
            .map(|(app, registration)| ClientAlertApp {
                app: app.clone(),
                app_name: registration.app_name.clone(),
                message: registration.message.clone(),
                call: registration.call.clone(),
                channel: registration.channel.clone(),
                game: registration.game.clone(),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use ratspeak_api::system::MissedCallAlert;

    use super::*;

    fn message_alert() -> MessageAlert {
        MessageAlert {
            text: "New message!".into(),
            tap: "ratspeak://open?kind=message&source={source}&thread={thread}".into(),
            plural: None,
            tap_many: None,
            title: None,
            preview: None,
        }
    }

    fn counted() -> BTreeMap<String, Registration> {
        let mut registrations = registered(true, true);
        let message = registrations
            .get_mut(MESSENGER)
            .unwrap()
            .message
            .as_mut()
            .unwrap();
        message.text = "New message received.".into();
        message.plural = Some("{count} new messages received.".into());
        message.tap_many = Some("ratspeak://open?kind=messages".into());
        registrations
    }

    /// Runs `happenings` over what is posted, as the hub does, keeping what posts.
    fn run(
        registrations: &BTreeMap<String, Registration>,
        posted: &mut BTreeMap<String, Posted>,
        happening: Happening<'_>,
    ) -> Vec<Action> {
        let actions = decide(registrations, posted, ON, happening);
        for action in &actions {
            match action {
                Action::Post(alert, about) => {
                    posted.insert(alert.id.clone(), about.clone());
                }
                Action::Withdraw(ids) => ids.iter().for_each(|id| {
                    posted.remove(id);
                }),
            }
        }
        actions
    }

    // The counted message alert: one alert, one id, counting the messages since
    // the person last saw them; a tap, a swipe, the app on screen or attaching starts it over.
    #[test]
    fn a_counted_message_alert_counts_up_in_place_and_starts_over_once_seen() {
        let registrations = counted();
        let mut posted = BTreeMap::new();
        let jo = "aa".repeat(16);
        let al = "bb".repeat(16);
        let texts = |actions: &[Action]| {
            posts(actions)
                .iter()
                .map(|alert| (alert.id.clone(), alert.text.clone(), alert.tap.clone()))
                .collect::<Vec<_>>()
        };
        let jo_tap = format!("ratspeak://open?kind=message&source={jo}&thread=");
        let first = run(
            &registrations,
            &mut posted,
            Happening::Attention(&message(&jo, "", false)),
        );
        assert_eq!(
            texts(&first),
            [(
                "messenger.messages".to_owned(),
                "New message received.".to_owned(),
                jo_tap.clone()
            )]
        );
        let second = run(
            &registrations,
            &mut posted,
            Happening::Attention(&message(&jo, "", false)),
        );
        assert_eq!(
            texts(&second),
            [(
                "messenger.messages".to_owned(),
                "2 new messages received.".to_owned(),
                jo_tap
            )],
            "the same id, counted, still the one conversation"
        );
        let shown = serde_json::to_string(posts(&second)[0]).unwrap();
        assert!(
            !shown.contains("Alice") && !shown.contains("secret"),
            "{shown}"
        );
        assert_eq!(posts(&second)[0].app_name.as_deref(), Some("Ratspeak"));
        let third = run(
            &registrations,
            &mut posted,
            Happening::Attention(&message(&al, "", false)),
        );
        assert_eq!(
            texts(&third),
            [(
                "messenger.messages".to_owned(),
                "3 new messages received.".to_owned(),
                "ratspeak://open?kind=messages".to_owned()
            )],
            "two conversations: the list"
        );
        // A side conversation of the same person counts as another conversation.
        let mut side = BTreeMap::new();
        run(
            &registrations,
            &mut side,
            Happening::Attention(&message(&jo, "", false)),
        );
        let threaded = run(
            &registrations,
            &mut side,
            Happening::Attention(&message(&jo, "0a1b", false)),
        );
        assert_eq!(posts(&threaded)[0].tap, "ratspeak://open?kind=messages");

        // Each way of seeing it withdraws it and starts the count over.
        for (case, happening) in [
            (
                "tapped or swiped away",
                Happening::Seen {
                    alert_id: "messenger.messages",
                },
            ),
            ("on screen", Happening::Shown { app: MESSENGER }),
            ("attached", Happening::Attached { app: MESSENGER }),
        ] {
            let mut posted = BTreeMap::new();
            run(
                &registrations,
                &mut posted,
                Happening::Attention(&message(&jo, "", false)),
            );
            run(
                &registrations,
                &mut posted,
                Happening::Attention(&message(&al, "", false)),
            );
            let seen = run(&registrations, &mut posted, happening);
            assert_eq!(
                seen,
                [Action::Withdraw(vec!["messenger.messages".into()])],
                "{case}"
            );
            let again = run(
                &registrations,
                &mut posted,
                Happening::Attention(&message(&al, "", false)),
            );
            assert_eq!(
                texts(&again),
                [(
                    "messenger.messages".to_owned(),
                    "New message received.".to_owned(),
                    format!("ratspeak://open?kind=message&source={al}&thread=")
                )],
                "{case}: the singular again"
            );
        }
        // Seeing another alert, or another app attaching, leaves the count.
        let mut posted = BTreeMap::new();
        run(
            &registrations,
            &mut posted,
            Happening::Attention(&message(&jo, "", false)),
        );
        assert!(
            run(
                &registrations,
                &mut posted,
                Happening::Seen {
                    alert_id: "messenger.call.77"
                }
            )
            .is_empty()
        );
        assert!(
            run(
                &registrations,
                &mut posted,
                Happening::Attached { app: "network_app" }
            )
            .is_empty()
        );
        let next = run(
            &registrations,
            &mut posted,
            Happening::Attention(&message(&jo, "", false)),
        );
        assert_eq!(posts(&next)[0].text, "2 new messages received.");
        // A muted conversation takes its alert only when it was the only one counted.
        assert!(
            !run(
                &registrations,
                &mut posted,
                Happening::Muted { source: &jo }
            )
            .is_empty()
        );
        let mut posted = BTreeMap::new();
        run(
            &registrations,
            &mut posted,
            Happening::Attention(&message(&jo, "", false)),
        );
        run(
            &registrations,
            &mut posted,
            Happening::Attention(&message(&al, "", false)),
        );
        assert!(
            run(
                &registrations,
                &mut posted,
                Happening::Muted { source: &jo }
            )
            .is_empty()
        );
        // A muted message counts nothing; an uncounted registration keeps an alert per conversation.
        assert!(
            run(
                &registrations,
                &mut posted,
                Happening::Attention(&message(&jo, "", true))
            )
            .is_empty()
        );
        let per_conversation = decide(
            &registered(true, false),
            &BTreeMap::new(),
            ON,
            Happening::Attention(&message(&jo, "", false)),
        );
        assert_eq!(
            posts(&per_conversation)[0].id,
            format!("messenger.message.{jo}")
        );
    }

    fn call_alert() -> CallAlert {
        CallAlert {
            text: "Incoming call from {name}".into(),
            hint: Some("Tap to answer or decline".into()),
            tap: "ratspeak://open?kind=call&call={call}".into(),
            answer: Some("ratspeak://answer?call={call}&source={source}".into()),
            decline: true,
            sound: Some("ring.caf".into()),
            missed: Some(MissedCallAlert {
                text: "Missed call".into(),
                tap: "ratspeak://open?kind=missed&call={call}&source={source}".into(),
                title: Some("{name}".into()),
                call_back: Some("ratspeak://call?to={source}".into()),
                message: Some("ratspeak://open?kind=message&source={source}&thread=".into()),
            }),
        }
    }

    fn registered(message: bool, call: bool) -> BTreeMap<String, Registration> {
        BTreeMap::from([(
            MESSENGER.to_owned(),
            Registration {
                app_name: Some("Ratspeak".into()),
                channel: None,
                game: None,
                message: message.then(message_alert),
                call: call.then(call_alert),
            },
        )])
    }

    fn message(source: &str, thread: &str, muted: bool) -> Attention {
        Attention::Message {
            source: source.into(),
            name: "Alice".into(),
            text: "the secret plan".into(),
            attachment: false,
            renderer: None,
            conversation: None,
            thread: thread.into(),
            muted,
        }
    }

    fn call(link_id: &str) -> Attention {
        Attention::Call {
            link_id: link_id.into(),
            from: "ff".repeat(16),
            name: "Alice".into(),
        }
    }

    const ON: Conditions = Conditions {
        notifications_on: true,
        messenger_visible: false,
        locked: false,
    };

    fn posts(actions: &[Action]) -> Vec<&ClientAlert> {
        actions
            .iter()
            .filter_map(|action| match action {
                Action::Post(alert, _) => Some(alert.as_ref()),
                Action::Withdraw(_) => None,
            })
            .collect()
    }

    fn rooms_and_games(preview: NotificationPreview) -> BTreeMap<String, Registration> {
        let mut registrations = registered(true, false);
        let registration = registrations.get_mut(MESSENGER).unwrap();
        registration.channel = Some(CountedAlert {
            text: "New channel message.".into(),
            plural: "{count} new channel messages.".into(),
            tap: "ratspeak://open?kind=channel&hub={hub}&room={room}".into(),
            tap_many: Some("ratspeak://open?kind=channels".into()),
            title: Some("{name} in {room}".into()),
            mention: Some("{name} mentioned you in {room}".into()),
            preview: Some(preview),
        });
        registration.game = Some(CountedAlert {
            text: "New game activity.".into(),
            plural: "{count} game updates.".into(),
            tap: "ratspeak://open?kind=game&session={session}".into(),
            tap_many: Some("ratspeak://open?kind=games".into()),
            title: Some("{name} made a move in {game}".into()),
            mention: Some("{name} challenged you to {game}".into()),
            preview: Some(preview),
        });
        registrations
    }

    fn post_in(room: &str, nickname: &str, text: &str, mentioned: bool) -> Attention {
        Attention::Channel {
            hub: "11".repeat(16),
            room: room.into(),
            nickname: Some(nickname.into()),
            notice: false,
            text: text.into(),
            mentioned,
        }
    }

    fn game_action(session: &str, command: &str) -> Attention {
        Attention::Game {
            session_id: session.into(),
            app_id: "chess".into(),
            game: "Chess".into(),
            from: "ab".repeat(16),
            name: "Rook".into(),
            command: command.into(),
            new_session: false,
        }
    }

    // Channels and games alert on iPhone through the app's
    // templates, counted per room and per game, as Previews allows.
    #[test]
    fn channel_and_game_alerts_count_per_room_and_game_as_previews_allow() {
        let shown = |actions: &[Action]| {
            posts(actions)
                .iter()
                .map(|alert| {
                    (
                        alert.id.clone(),
                        alert.title.clone(),
                        alert.text.clone(),
                        alert.tap.clone(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let general = "67656e6572616c";
        let tap = format!(
            "ratspeak://open?kind=channel&hub={}&room={general}",
            "11".repeat(16)
        );

        let registrations = rooms_and_games(NotificationPreview::NameAndMessage);
        let mut posted = BTreeMap::new();
        let first = run(
            &registrations,
            &mut posted,
            Happening::Attention(&post_in("general", "Scout", "@Field Rat\ncheck in", true)),
        );
        assert_eq!(
            shown(&first),
            [(
                format!("messenger.channel.{}.{general}", "11".repeat(16)),
                Some("Scout mentioned you in general".into()),
                "@Field Rat check in".into(),
                tap.clone(),
            )]
        );
        assert_eq!(posts(&first)[0].kind, AlertKind::Channel);
        let second = run(
            &registrations,
            &mut posted,
            Happening::Attention(&post_in("general", "Scout", "anyone?", false)),
        );
        assert_eq!(
            shown(&second)[0].1.as_deref(),
            Some("Scout in general"),
            "a room set to notify for all messages"
        );
        // A nickname that reads like a placeholder stays as it is.
        let odd = run(
            &registrations,
            &mut posted,
            Happening::Attention(&post_in("general", "{room}", "hi", false)),
        );
        assert_eq!(shown(&odd)[0].1.as_deref(), Some("{room} in general"));

        let registrations = rooms_and_games(NotificationPreview::NameOnly);
        let mut posted = BTreeMap::new();
        run(
            &registrations,
            &mut posted,
            Happening::Attention(&post_in("general", "Scout", "secret", true)),
        );
        let again = run(
            &registrations,
            &mut posted,
            Happening::Attention(&post_in("general", "Scout", "secret", true)),
        );
        assert_eq!(
            shown(&again)[0].2,
            "2 new channel messages.",
            "name only counts the room's posts and never shows them"
        );
        let other = run(
            &registrations,
            &mut posted,
            Happening::Attention(&post_in("random", "Scout", "secret", true)),
        );
        assert_eq!(shown(&other)[0].2, "New channel message.", "per room");

        // Neither: one alert across rooms under the app's name, the list once several.
        let registrations = rooms_and_games(NotificationPreview::Neither);
        let mut posted = BTreeMap::new();
        let first = run(
            &registrations,
            &mut posted,
            Happening::Attention(&post_in("general", "Scout", "secret", true)),
        );
        assert_eq!(
            shown(&first),
            [(
                "messenger.channels".into(),
                None,
                "New channel message.".into(),
                tap.clone()
            )]
        );
        let second = run(
            &registrations,
            &mut posted,
            Happening::Attention(&post_in("random", "Scout", "secret", true)),
        );
        assert_eq!(
            shown(&second),
            [(
                "messenger.channels".into(),
                None,
                "2 new channel messages.".into(),
                "ratspeak://open?kind=channels".into()
            )]
        );
        // Seen, or the app attaching, starts it over.
        let seen = run(
            &registrations,
            &mut posted,
            Happening::Seen {
                alert_id: "messenger.channels",
            },
        );
        assert_eq!(seen, [Action::Withdraw(vec!["messenger.channels".into()])]);

        // Games: a challenge under its own title, then moves counted per game.
        let registrations = rooms_and_games(NotificationPreview::NameOnly);
        let mut posted = BTreeMap::new();
        let challenge = run(
            &registrations,
            &mut posted,
            Happening::Attention(&game_action("s1", "challenge")),
        );
        assert_eq!(
            shown(&challenge),
            [(
                "messenger.game.s1".into(),
                Some("Rook challenged you to Chess".into()),
                "New game activity.".into(),
                "ratspeak://open?kind=game&session=s1".into()
            )]
        );
        assert_eq!(posts(&challenge)[0].kind, AlertKind::Game);
        let moved = run(
            &registrations,
            &mut posted,
            Happening::Attention(&game_action("s1", "move")),
        );
        assert_eq!(
            shown(&moved)[0].1.as_deref(),
            Some("Rook made a move in Chess")
        );
        assert_eq!(shown(&moved)[0].2, "2 game updates.");
        // An action that opened a session is a challenge whatever its command.
        let mut opened = game_action("s2", "move");
        if let Attention::Game { new_session, .. } = &mut opened {
            *new_session = true;
        }
        let challenged = run(&registrations, &mut posted, Happening::Attention(&opened));
        assert_eq!(
            shown(&challenged)[0].1.as_deref(),
            Some("Rook challenged you to Chess")
        );
        posted.remove("messenger.game.s2");
        let attached = run(
            &registrations,
            &mut posted,
            Happening::Attached { app: MESSENGER },
        );
        assert_eq!(
            attached,
            [Action::Withdraw(vec!["messenger.game.s1".into()])]
        );

        // Nothing posts for an app that registered no template, or while it is on screen.
        let plain = registered(true, true);
        assert!(
            decide(
                &plain,
                &BTreeMap::new(),
                ON,
                Happening::Attention(&game_action("s1", "move"))
            )
            .is_empty()
        );
        let visible = Conditions {
            messenger_visible: true,
            ..ON
        };
        assert!(
            decide(
                &registrations,
                &BTreeMap::new(),
                visible,
                Happening::Attention(&post_in("general", "Scout", "hi", true))
            )
            .is_empty()
        );
    }

    #[test]
    fn channel_and_game_templates_take_only_their_own_placeholders() {
        let mut registration = rooms_and_games(NotificationPreview::Neither)
            .remove(MESSENGER)
            .unwrap();
        assert_eq!(validate(&registration), Ok(()));
        registration.channel.as_mut().unwrap().text = "From {name}".into();
        assert!(
            validate(&registration).is_err(),
            "a channel's text names no one"
        );
        registration.channel.as_mut().unwrap().text = "New channel message.".into();
        registration.game.as_mut().unwrap().tap = "ratspeak://open?room={room}".into();
        assert!(
            validate(&registration).is_err(),
            "a game's tap names its session"
        );
        registration.game.as_mut().unwrap().tap = "https://example.org/{session}".into();
        assert!(validate(&registration).is_err(), "the app's own scheme");
    }

    // Whether an attention posts, case by case.
    #[test]
    fn an_app_posts_only_what_it_registered_while_away_with_notifications_on() {
        let source = "aa".repeat(16);
        let messaged = message(&source, "", false);
        let rang = call(&"77".repeat(16));
        let visible = Conditions {
            messenger_visible: true,
            ..ON
        };
        let off = Conditions {
            notifications_on: false,
            ..ON
        };
        let muted = message(&source, "", true);
        let game = Attention::Game {
            session_id: "s".into(),
            app_id: "a".into(),
            game: "g".into(),
            from: "f".into(),
            name: "n".into(),
            command: "c".into(),
            new_session: false,
        };
        type Case<'a> = (
            &'a str,
            BTreeMap<String, Registration>,
            Conditions,
            &'a Attention,
            usize,
        );
        let table: [Case<'_>; 10] = [
            (
                "message, registered",
                registered(true, false),
                ON,
                &messaged,
                1,
            ),
            (
                "message, not registered",
                registered(false, true),
                ON,
                &messaged,
                0,
            ),
            (
                "message, nothing registered",
                BTreeMap::new(),
                ON,
                &messaged,
                0,
            ),
            (
                "message, messenger on screen",
                registered(true, true),
                visible,
                &messaged,
                0,
            ),
            (
                "message, notifications off",
                registered(true, true),
                off,
                &messaged,
                0,
            ),
            ("message, muted", registered(true, true), ON, &muted, 0),
            ("call, registered", registered(false, true), ON, &rang, 1),
            (
                "call, not registered",
                registered(true, false),
                ON,
                &rang,
                0,
            ),
            (
                "call, messenger on screen",
                registered(true, true),
                visible,
                &rang,
                0,
            ),
            ("game", registered(true, true), ON, &game, 0),
        ];
        for (case, registrations, now, attention, expected) in table {
            let actions = decide(
                &registrations,
                &BTreeMap::new(),
                now,
                Happening::Attention(attention),
            );
            assert_eq!(posts(&actions).len(), expected, "{case}");
        }
    }

    // A message alert names no one; a call alert names the caller and links
    // to the call.
    #[test]
    fn a_message_alert_says_only_its_text_and_a_call_alert_names_the_caller() {
        let source = "aa".repeat(16);
        let thread = "bb".repeat(8);
        let actions = decide(
            &registered(true, true),
            &BTreeMap::new(),
            ON,
            Happening::Attention(&message(&source, &thread, false)),
        );
        let alert = posts(&actions)[0];
        assert_eq!(alert.text, "New message!");
        assert_eq!(alert.app_name.as_deref(), Some("Ratspeak"));
        assert_eq!(
            alert.tap,
            format!("ratspeak://open?kind=message&source={source}&thread={thread}")
        );
        assert_eq!(alert.id, format!("messenger.message.{source}.{thread}"));
        assert_eq!((alert.kind, alert.decline), (AlertKind::Message, false));
        assert_eq!(alert.hint, None);
        let shown = serde_json::to_string(alert).unwrap();
        assert!(
            !shown.contains("Alice") && !shown.contains("secret"),
            "{shown}"
        );

        let link = "77".repeat(16);
        let actions = decide(
            &registered(true, true),
            &BTreeMap::new(),
            ON,
            Happening::Attention(&call(&link)),
        );
        let alert = posts(&actions)[0];
        assert_eq!(alert.text, "Incoming call from Alice");
        assert_eq!(alert.app_name.as_deref(), Some("Ratspeak"));
        assert_eq!(alert.tap, format!("ratspeak://open?kind=call&call={link}"));
        assert_eq!(
            alert.answer.as_deref(),
            Some(format!("ratspeak://answer?call={link}&source={}", "ff".repeat(16)).as_str())
        );
        assert_eq!(alert.id, format!("messenger.call.{link}"));
        assert!(alert.decline);
        assert_eq!(alert.sound.as_deref(), Some("ring.caf"));
        assert_eq!(alert.hint.as_deref(), Some("Tap to answer or decline"));
    }

    // What withdraws, case by case.
    #[test]
    fn alerts_withdraw_when_what_they_were_about_changes() {
        let posted = BTreeMap::from([
            (
                "messenger.message.aa".to_owned(),
                Posted {
                    app: MESSENGER.into(),
                    about: About::Conversation {
                        source: "aa".into(),
                    },
                },
            ),
            (
                "messenger.call.77".to_owned(),
                Posted {
                    app: MESSENGER.into(),
                    about: About::Call {
                        link_id: "77".into(),
                        from: "ff".into(),
                        name: "Alice".into(),
                    },
                },
            ),
            (
                "messenger.missed.66".to_owned(),
                Posted {
                    app: MESSENGER.into(),
                    about: About::Missed {
                        link_id: "66".into(),
                    },
                },
            ),
        ]);
        let all = [
            "messenger.call.77",
            "messenger.message.aa",
            "messenger.missed.66",
        ];
        let table: [(&str, Happening<'_>, &[&str]); 10] = [
            (
                "the call settled",
                Happening::CallSettled { link_id: "77" },
                &["messenger.call.77"],
            ),
            (
                "another call settled",
                Happening::CallSettled { link_id: "88" },
                &[],
            ),
            (
                "a missed call's call settles again",
                Happening::CallSettled { link_id: "66" },
                &[],
            ),
            (
                "the messenger showed",
                Happening::Shown { app: MESSENGER },
                &all,
            ),
            (
                "another app showed",
                Happening::Shown { app: "browser" },
                &[],
            ),
            (
                "the conversation muted",
                Happening::Muted { source: "aa" },
                &["messenger.message.aa"],
            ),
            (
                "another conversation muted",
                Happening::Muted { source: "bb" },
                &[],
            ),
            ("notifications off", Happening::NotificationsOff, &all),
            ("a switch or a lock", Happening::IdentityGone, &all),
            (
                "the messenger unregistered",
                Happening::Unregistered { app: MESSENGER },
                &all,
            ),
        ];
        for (case, happening, expected) in table {
            let withdrawn: Vec<String> = decide(&registered(true, true), &posted, ON, happening)
                .into_iter()
                .flat_map(|action| match action {
                    Action::Withdraw(ids) => ids,
                    Action::Post(..) => panic!("{case} posted"),
                })
                .collect();
            assert_eq!(withdrawn, expected, "{case}");
        }
    }

    #[test]
    fn registrations_are_refused_unless_their_texts_and_links_keep_to_the_rules() {
        assert!(validate(&registered(true, true).remove(MESSENGER).unwrap()).is_ok());
        let hide_callers = Registration {
            app_name: None,
            channel: None,
            game: None,
            message: None,
            call: Some(CallAlert {
                text: "Incoming call – tap to see who!".into(),
                hint: None,
                answer: None,
                sound: None,
                ..call_alert()
            }),
        };
        assert!(validate(&hide_callers).is_ok());
        for name in ["", " ", "Rat\nspeak", "Ratspeak {name}"] {
            let named = Registration {
                app_name: Some(name.into()),
                ..hide_callers.clone()
            };
            assert!(validate(&named).is_err(), "app name {name:?}");
        }
        let long = Registration {
            app_name: Some("x".repeat(MAX_TEXT + 1)),
            ..hide_callers.clone()
        };
        assert!(validate(&long).is_err());
        let refused_message = |text: &str, tap: &str| {
            validate(&Registration {
                app_name: None,
                channel: None,
                game: None,
                message: Some(MessageAlert {
                    text: text.into(),
                    tap: tap.into(),
                    plural: None,
                    tap_many: None,
                    title: None,
                    preview: None,
                }),
                call: None,
            })
        };
        let tap = "ratspeak://open?source={source}";
        for text in [
            "New message from {name}",
            "{source}",
            "New {",
            "New }",
            "",
            " ",
            "line\nbreak",
        ] {
            assert!(refused_message(text, tap).is_err(), "message text {text:?}");
        }
        assert!(refused_message(&"x".repeat(MAX_TEXT + 1), tap).is_err());
        assert!(validate(&counted().remove(MESSENGER).unwrap()).is_ok());
        let refused_counted = |change: &dyn Fn(&mut MessageAlert)| {
            let mut registration = counted().remove(MESSENGER).unwrap();
            change(registration.message.as_mut().unwrap());
            validate(&registration).is_err()
        };
        assert!(refused_counted(
            &|message| message.plural = Some("{name} wrote".into())
        ));
        assert!(refused_counted(&|message| message.plural = Some(" ".into())));
        assert!(refused_counted(
            &|message| message.tap_many = Some("ratspeak://open?{source}".into())
        ));
        assert!(refused_counted(
            &|message| message.tap_many = Some("https://x".into())
        ));
        for link in [
            "https://example.com/{source}",
            "http://example.com",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "Ratspeak://open",
            "1ratspeak://open",
            "no-scheme",
            "ratspeak://open?call={call}",
            "ratspeak://open?x={name}",
            "ratspeak://open with space",
        ] {
            assert!(
                refused_message("New message!", link).is_err(),
                "link {link:?}"
            );
        }
        let long = format!("ratspeak://{}", "x".repeat(MAX_LINK));
        assert!(refused_message("New message!", &long).is_err());
        let refused_call = |change: &dyn Fn(&mut CallAlert)| {
            let mut alert = call_alert();
            change(&mut alert);
            validate(&Registration {
                app_name: None,
                channel: None,
                game: None,
                message: None,
                call: Some(alert),
            })
            .is_err()
        };
        assert!(refused_call(&|alert| alert.text = "From {source}".into()));
        for hint in ["Call {name} back", "", " ", "two\nlines"] {
            assert!(
                refused_call(&|alert| alert.hint = Some(hint.into())),
                "hint {hint:?}"
            );
        }
        assert!(refused_call(
            &|alert| alert.hint = Some("x".repeat(MAX_TEXT + 1))
        ));
        assert!(refused_call(
            &|alert| alert.tap = "ratspeak://open?{thread}".into()
        ));
        assert!(refused_call(
            &|alert| alert.answer = Some("https://x".into())
        ));
        for sound in ["../ring.caf", ".caf", "ring.mp3", "ring", "a/b.caf", ""] {
            assert!(
                refused_call(&|alert| alert.sound = Some(sound.into())),
                "sound {sound:?}"
            );
        }
        assert!(!refused_call(
            &|alert| alert.sound = Some("Ring-1.AIFF".into())
        ));
        let refused_missed = |text: &str, tap: &str| {
            refused_call(&|alert| {
                alert.missed = Some(MissedCallAlert {
                    text: text.into(),
                    tap: tap.into(),
                    title: None,
                    call_back: None,
                    message: None,
                })
            })
        };
        assert!(!refused_missed(
            "Missed call!",
            "ratspeak://open?call={call}&source={source}"
        ));
        assert!(refused_missed("Missed call from {name}", "ratspeak://open"));
        assert!(refused_missed("", "ratspeak://open"));
        assert!(refused_missed("Missed call!", "https://example.com"));
        assert!(refused_missed("Missed call!", "ratspeak://open?{thread}"));
        // A tap or Answer may carry the caller's name; a missed call's title may name them, its
        // actions only the caller's address.
        assert!(!refused_call(
            &|alert| alert.tap = "ratspeak://open?kind=call&call={call}&name={name}".into()
        ));
        assert!(!refused_call(
            &|alert| alert.answer = Some("ratspeak://answer?call={call}&name={name}".into())
        ));
        let refused_missed_part = |change: &dyn Fn(&mut MissedCallAlert)| {
            refused_call(&|alert| {
                let mut missed = call_alert().missed.unwrap();
                change(&mut missed);
                alert.missed = Some(missed);
            })
        };
        assert!(refused_missed_part(
            &|missed| missed.title = Some("{source}".into())
        ));
        assert!(refused_missed_part(
            &|missed| missed.title = Some(" ".into())
        ));
        assert!(refused_missed_part(
            &|missed| missed.title = Some("a\nb".into())
        ));
        assert!(refused_missed_part(
            &|missed| missed.call_back = Some("ratspeak://call?to={name}".into())
        ));
        assert!(refused_missed_part(
            &|missed| missed.call_back = Some("tel:{source}".into())
        ));
        assert!(refused_missed_part(
            &|missed| missed.message = Some("ratspeak://open?call={call}".into())
        ));
    }

    fn at_level(level: NotificationPreview) -> BTreeMap<String, Registration> {
        let mut registrations = counted();
        let message = registrations
            .get_mut(MESSENGER)
            .unwrap()
            .message
            .as_mut()
            .unwrap();
        message.title = Some("Message from {name}.".into());
        message.preview = Some(level);
        registrations
    }

    // Previews on iPhone: only the level the app registered lets Ratspeak Core
    // name the sender or show the text. Neither names no one and shows no text; Name only counts per
    // conversation under the sender's name; Name and message shows the text under it.
    #[test]
    fn previews_decide_what_a_message_alert_shows_and_how_it_counts() {
        let jo = "aa".repeat(16);
        let al = "bb".repeat(16);
        let shown =
            |alert: &ClientAlert| (alert.id.clone(), alert.title.clone(), alert.text.clone());

        // Neither: the gate. One alert, the app's name, the count, never the sender or text.
        let neither = at_level(NotificationPreview::Neither);
        let mut posted = BTreeMap::new();
        let first = run(
            &neither,
            &mut posted,
            Happening::Attention(&message(&jo, "", false)),
        );
        let alert = posts(&first)[0];
        assert_eq!(
            shown(alert),
            (
                "messenger.messages".into(),
                None,
                "New message received.".into()
            )
        );
        let wire = serde_json::to_string(alert).unwrap();
        assert!(
            !wire.contains("Alice") && !wire.contains("secret"),
            "{wire}"
        );

        // Name only: one counted alert per conversation, titled with the sender.
        let name_only = at_level(NotificationPreview::NameOnly);
        let mut posted = BTreeMap::new();
        run(
            &name_only,
            &mut posted,
            Happening::Attention(&message(&jo, "", false)),
        );
        let second = run(
            &name_only,
            &mut posted,
            Happening::Attention(&message(&jo, "", false)),
        );
        let other = run(
            &name_only,
            &mut posted,
            Happening::Attention(&message(&al, "", false)),
        );
        assert_eq!(
            shown(posts(&second)[0]),
            (
                format!("messenger.messages.{jo}"),
                Some("Message from Alice.".into()),
                "2 new messages received.".into()
            )
        );
        assert_eq!(
            shown(posts(&other)[0]),
            (
                format!("messenger.messages.{al}"),
                Some("Message from Alice.".into()),
                "New message received.".into()
            ),
            "its own alert and count"
        );
        assert!(
            !serde_json::to_string(posts(&second)[0])
                .unwrap()
                .contains("secret")
        );
        assert_eq!(
            posts(&second)[0].tap,
            format!("ratspeak://open?kind=message&source={jo}&thread=")
        );
        // A tap or swipe on one starts only its own count over.
        run(
            &name_only,
            &mut posted,
            Happening::Seen {
                alert_id: &format!("messenger.messages.{jo}"),
            },
        );
        let again = run(
            &name_only,
            &mut posted,
            Happening::Attention(&message(&jo, "", false)),
        );
        assert_eq!(posts(&again)[0].text, "New message received.");
        let next = run(
            &name_only,
            &mut posted,
            Happening::Attention(&message(&al, "", false)),
        );
        assert_eq!(posts(&next)[0].text, "2 new messages received.");

        // Name and message: the sender over the text, one per conversation, a side conversation named.
        let full = at_level(NotificationPreview::NameAndMessage);
        let mut side = message(&jo, "0a1b", false);
        if let Attention::Message { conversation, .. } = &mut side {
            *conversation = Some("Plans".into());
        }
        let shown_text = run(&full, &mut BTreeMap::new(), Happening::Attention(&side));
        assert_eq!(
            shown(posts(&shown_text)[0]),
            (
                format!("messenger.messages.{jo}.0a1b"),
                Some("Message from Alice · Plans.".into()),
                "the secret plan".into()
            )
        );
        // A sender's name with control characters titles nothing; the app's name stands.
        let mut odd = message(&jo, "", false);
        if let Attention::Message { name, .. } = &mut odd {
            *name = "Al\u{7}ice".into();
        }
        let untitled = run(&full, &mut BTreeMap::new(), Happening::Attention(&odd));
        assert_eq!(posts(&untitled)[0].title, None);
        // No level registered: the most private.
        let unset = run(
            &counted(),
            &mut BTreeMap::new(),
            Happening::Attention(&message(&jo, "", false)),
        );
        assert_eq!(
            shown(posts(&unset)[0]),
            (
                "messenger.messages".into(),
                None,
                "New message received.".into()
            )
        );
        // A title may name only the sender.
        let mut bad = at_level(NotificationPreview::NameOnly)
            .remove(MESSENGER)
            .unwrap();
        bad.message.as_mut().unwrap().title = Some("From {source}".into());
        assert!(validate(&bad).is_err());
    }

    // A call's links carry the caller's name, encoded and bounded; one with control characters
    // carries none.
    #[test]
    fn a_call_alerts_links_carry_the_callers_name_encoded() {
        let link = "77".repeat(16);
        let mut registrations = registered(false, true);
        let alert = registrations
            .get_mut(MESSENGER)
            .unwrap()
            .call
            .as_mut()
            .unwrap();
        alert.tap = "ratspeak://open?kind=call&call={call}&name={name}".into();
        alert.answer = Some("ratspeak://answer?call={call}&name={name}".into());
        let named = |name: &str| {
            let attention = Attention::Call {
                link_id: link.clone(),
                from: "ff".repeat(16),
                name: name.into(),
            };
            let actions = decide(
                &registrations,
                &BTreeMap::new(),
                ON,
                Happening::Attention(&attention),
            );
            let alert = posts(&actions)[0].clone();
            (alert.tap, alert.answer.unwrap())
        };
        let (tap, answer) = named("Jo Lindqvist & Co/é");
        assert_eq!(
            tap,
            format!(
                "ratspeak://open?kind=call&call={link}&name=Jo%20Lindqvist%20%26%20Co%2F%C3%A9"
            )
        );
        assert_eq!(
            answer,
            format!("ratspeak://answer?call={link}&name=Jo%20Lindqvist%20%26%20Co%2F%C3%A9")
        );
        let (tap, _) = named(&"x".repeat(80));
        assert!(tap.ends_with(&format!("&name={}", "x".repeat(64))), "{tap}");
        let (tap, _) = named("Jo\u{7}Lindqvist");
        assert!(tap.ends_with("&name="), "{tap}");
        let (tap, _) = named("  Jo  ");
        assert!(tap.ends_with("&name=Jo"), "{tap}");
    }

    fn ringing_posted(link: &str) -> BTreeMap<String, Posted> {
        ringing_from(link, "Alice")
    }

    fn ringing_from(link: &str, name: &str) -> BTreeMap<String, Posted> {
        BTreeMap::from([(
            format!("messenger.call.{link}"),
            Posted {
                app: MESSENGER.into(),
                about: About::Call {
                    link_id: link.into(),
                    from: "ff".repeat(16),
                    name: name.into(),
                },
            },
        )])
    }

    // The ring sounds once: the call stays one alert, silent, until it stops ringing.
    #[test]
    fn a_ringing_call_posts_once_however_often_it_is_heard() {
        let link = "77".repeat(16);
        let again = decide(
            &registered(true, true),
            &ringing_posted(&link),
            ON,
            Happening::Attention(&call(&link)),
        );
        assert!(again.is_empty(), "{again:?}");
        let other = "88".repeat(16);
        let next = decide(
            &registered(true, true),
            &ringing_posted(&link),
            ON,
            Happening::Attention(&call(&other)),
        );
        assert_eq!(posts(&next)[0].id, format!("messenger.call.{other}"));
    }

    // A call that rang out swaps its ringing alert for "Missed call!"; one
    // answered or declined only goes.
    #[test]
    fn a_call_that_rang_out_leaves_a_missed_alert_in_place_of_its_ringing_one() {
        let link = "77".repeat(16);
        let ringing = ringing_posted(&link);
        let actions = decide(
            &registered(true, true),
            &ringing,
            ON,
            Happening::CallMissed { link_id: &link },
        );
        let [Action::Withdraw(ids), Action::Post(alert, posted)] = &actions[..] else {
            panic!("withdraw, then post: {actions:?}");
        };
        assert_eq!(ids, &[format!("messenger.call.{link}")]);
        assert_eq!(alert.id, format!("messenger.missed.{link}"));
        assert_eq!(alert.kind, AlertKind::Missed);
        assert_eq!(alert.app_name.as_deref(), Some("Ratspeak"));
        assert_eq!(alert.text, "Missed call");
        assert_eq!(alert.title.as_deref(), Some("Alice"), "it names the caller");
        assert_eq!(
            alert.tap,
            format!(
                "ratspeak://open?kind=missed&call={link}&source={}",
                "ff".repeat(16)
            )
        );
        assert_eq!(
            (alert.call_back.as_deref(), alert.message.as_deref()),
            (
                Some(format!("ratspeak://call?to={}", "ff".repeat(16)).as_str()),
                Some(
                    format!(
                        "ratspeak://open?kind=message&source={}&thread=",
                        "ff".repeat(16)
                    )
                    .as_str()
                )
            )
        );
        assert_eq!(
            (
                alert.answer.as_deref(),
                alert.decline,
                alert.sound.as_deref(),
                alert.hint.as_deref()
            ),
            (None, false, None, None),
            "a missed call takes no hint"
        );
        assert_eq!(
            posted.about,
            About::Missed {
                link_id: link.clone()
            }
        );

        // Answered or declined: the ringing alert goes and nothing replaces it.
        let settled = decide(
            &registered(true, true),
            &ringing,
            ON,
            Happening::CallSettled { link_id: &link },
        );
        assert_eq!(
            settled,
            [Action::Withdraw(vec![format!("messenger.call.{link}")])]
        );

        // No missed alert where none was registered, while Ratspeak is on screen or alerts are off,
        // for another call, or for a call whose ringing alert already went.
        let mut no_missed = registered(true, true);
        no_missed
            .get_mut(MESSENGER)
            .unwrap()
            .call
            .as_mut()
            .unwrap()
            .missed = None;
        let visible = Conditions {
            messenger_visible: true,
            ..ON
        };
        let off = Conditions {
            notifications_on: false,
            ..ON
        };
        for (case, registrations, now, posted) in [
            ("not registered", no_missed, ON, ringing.clone()),
            (
                "on screen",
                registered(true, true),
                visible,
                ringing.clone(),
            ),
            ("alerts off", registered(true, true), off, ringing.clone()),
            (
                "its alert went",
                registered(true, true),
                ON,
                BTreeMap::new(),
            ),
        ] {
            let actions = decide(
                &registrations,
                &posted,
                now,
                Happening::CallMissed { link_id: &link },
            );
            assert!(posts(&actions).is_empty(), "{case}");
        }
        let other = decide(
            &registered(true, true),
            &ringing,
            ON,
            Happening::CallMissed { link_id: "88" },
        );
        assert!(other.is_empty(), "another call: {other:?}");

        // A caller the host cannot name, or a registration without a title (Hide callers), leaves
        // the app's name as its title.
        let unnamed = decide(
            &registered(true, true),
            &ringing_from(&link, ""),
            ON,
            Happening::CallMissed { link_id: &link },
        );
        assert_eq!(posts(&unnamed)[0].title, None);
        let mut untitled = registered(true, true);
        let missed = untitled.get_mut(MESSENGER).unwrap().call.as_mut().unwrap();
        missed.missed.as_mut().unwrap().title = None;
        let hidden = decide(
            &untitled,
            &ringing,
            ON,
            Happening::CallMissed { link_id: &link },
        );
        assert_eq!(posts(&hidden)[0].title, None);
        assert!(
            !serde_json::to_string(posts(&hidden)[0])
                .unwrap()
                .contains("Alice")
        );
    }

    #[test]
    fn a_call_settles_when_it_ends_or_is_answered() {
        let link = "77".repeat(16);
        let ended = serde_json::json!({"type": "terminated", "link_id": link, "reason": null});
        assert_eq!(settled_call(&ended), Some((link.clone(), true)));
        let ringing = serde_json::json!({
            "type": "incoming", "link_id": link, "remote_identity": "r",
            "remote_lxmf_destination": "d",
        });
        assert_eq!(settled_call(&ringing), None);
        let snapshot = |status: &str, answered: bool| {
            serde_json::json!({
                "type": "snapshot", "external_busy": false, "pending_link_count": 0,
                "audio": null,
                "active_call": {
                    "link_id": link, "remote_identity": "r", "remote_lxmf_destination": "d",
                    "role": "incoming", "status": status, "profile": null,
                    "push_to_talk": false, "ptt_input_serial": 0, "answered": answered,
                },
            })
        };
        assert_eq!(settled_call(&snapshot("ringing", false)), None);
        assert_eq!(
            settled_call(&snapshot("established", false)),
            Some((link.clone(), false))
        );
        assert_eq!(
            settled_call(&snapshot("connecting", true)),
            Some((link, false))
        );
    }
}

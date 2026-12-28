//! Forward rules: on every new message the first rule that matches adds its subscriber and sets its status.

use anyhow::{Context as _, Result, bail};
use hc_inbox_proto::{Address, AddressKind, HistoryEvent, Message, Status};
use regex::Regex;
use serde::Deserialize;

/// One `[[forward]]` table.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForwardConfig {
    pub name: String,
    /// Every condition given must hold; none matches every message.
    #[serde(default, rename = "match")]
    pub when: MatchConfig,
    /// The subscriber to add, such as `bot:triage`.
    pub to: String,
    /// Defaults to `triage`.
    pub set_status: Option<Status>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatchConfig {
    /// A glob on the source: `*` matches any text and `?` one character.
    pub source: Option<String>,
    /// The status the message was published with.
    pub status: Option<Status>,
    /// A label the message carries.
    pub label: Option<String>,
    /// The kind of the sender's address.
    pub sender: Option<AddressKind>,
    /// A regular expression that must match somewhere in the title.
    pub title: Option<String>,
}

/// A rule ready to match: its address parsed and its conditions compiled.
#[derive(Debug, Clone)]
pub struct Rule {
    name: String,
    when: Matcher,
    to: Address,
    set_status: Status,
}

impl Rule {
    pub fn new(config: &ForwardConfig) -> Result<Self> {
        if config.name.trim().is_empty() {
            bail!("a forward rule needs a name");
        }
        let to: Address = config
            .to
            .parse()
            .map_err(|err: String| anyhow::anyhow!("to {:?}: {err}", config.to))?;
        let set_status = config.set_status.unwrap_or(Status::Triage);
        if set_status == Status::New {
            bail!("set_status can't be new: the rule decides where a new message goes");
        }
        Ok(Self {
            name: config.name.clone(),
            when: Matcher::new(&config.when)?,
            to,
            set_status,
        })
    }

    pub fn matches(&self, message: &Message) -> bool {
        self.when.matches(message)
    }
}

/// A `match` table ready to test messages: its title regex compiled.
#[derive(Debug, Clone)]
pub struct Matcher {
    source: Option<String>,
    status: Option<Status>,
    label: Option<String>,
    sender: Option<AddressKind>,
    title: Option<Regex>,
}

impl Matcher {
    pub fn new(config: &MatchConfig) -> Result<Self> {
        let title = config
            .title
            .as_deref()
            .map(Regex::new)
            .transpose()
            .context("match.title is not a valid regular expression")?;
        Ok(Self {
            source: config.source.clone(),
            status: config.status,
            label: config.label.clone(),
            sender: config.sender,
            title,
        })
    }

    pub fn matches(&self, message: &Message) -> bool {
        self.source
            .as_deref()
            .is_none_or(|pattern| glob(pattern, &message.source))
            && self.status.is_none_or(|status| status == message.status)
            && self
                .label
                .as_ref()
                .is_none_or(|label| message.labels.contains(label))
            && self.sender.is_none_or(|kind| {
                message
                    .sender
                    .as_ref()
                    .is_some_and(|sender| sender.kind == kind)
            })
            && self
                .title
                .as_ref()
                .is_none_or(|title| title.is_match(&message.title))
    }
}

/// Builds the rules, refusing duplicate names.
pub fn rules(configs: &[ForwardConfig]) -> Result<Vec<Rule>> {
    let mut rules: Vec<Rule> = Vec::with_capacity(configs.len());
    for config in configs {
        let rule = Rule::new(config).with_context(|| format!("forward {:?}", config.name))?;
        if rules.iter().any(|other| other.name == rule.name) {
            bail!("two forward rules are named {:?}", rule.name);
        }
        rules.push(rule);
    }
    Ok(rules)
}

/// Decides where a message being published goes. A message without subscribers, or with `check_rules`, goes through
/// the rules, and the first match adds its subscriber and sets its status. A message still `new` after that becomes
/// `triage` when it has a subscriber other than the user, else `pending`. Returns the `forwarded` event of a match.
pub fn route(rules: &[Rule], message: &mut Message, check_rules: bool) -> Option<HistoryEvent> {
    let mut forwarded = None;
    if (message.subscribers.is_empty() || check_rules)
        && let Some(rule) = rules.iter().find(|rule| rule.matches(message))
    {
        if !message.has_subscriber(&rule.to) {
            message.subscribers.push(rule.to.clone());
        }
        message.status = rule.set_status;
        message.resolution = None;
        forwarded = Some(HistoryEvent::Forwarded {
            to: rule.to.clone(),
            rule: Some(rule.name.clone()),
        });
    }
    if message.status == Status::New {
        let delivered = message
            .subscribers
            .iter()
            .any(|subscriber| subscriber.kind != AddressKind::User);
        message.status = if delivered {
            Status::Triage
        } else {
            Status::Pending
        };
    }
    forwarded
}

/// Whether `text` matches `pattern`, where `*` matches any run of characters and `?` exactly one.
pub fn glob(pattern: &str, text: &str) -> bool {
    let mut pat = pattern.chars();
    let mut txt = text.chars();
    let mut star: Option<(std::str::Chars<'_>, std::str::Chars<'_>)> = None;

    while let Some(tc) = txt.clone().next() {
        let mut next_pat = pat.clone();
        match next_pat.next() {
            Some('*') => {
                pat = next_pat;
                star = Some((pat.clone(), txt.clone()));
            }
            Some(pc) if pc == '?' || pc == tc => {
                pat = next_pat;
                txt.next();
            }
            _ => match &mut star {
                Some((star_pat, star_txt)) => {
                    star_txt.next();
                    pat = star_pat.clone();
                    txt = star_txt.clone();
                }
                None => return false,
            },
        }
    }
    pat.all(|c| c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn message(source: &str, title: &str) -> Message {
        serde_json::from_value(json!({
            "id": "msg_x", "version": 1, "status": "new", "source": source, "title": title,
            "labels": ["ci"], "sender": { "kind": "hc", "address": "t12" },
            "created": "2026-01-02T03:04:05Z", "updated": "2026-01-02T03:04:05Z"
        }))
        .unwrap()
    }

    fn rules_from(toml: &str) -> Result<Vec<Rule>> {
        #[derive(Deserialize)]
        struct File {
            forward: Vec<ForwardConfig>,
        }
        rules(&toml::from_str::<File>(toml)?.forward)
    }

    #[test]
    fn glob_matches_stars_and_question_marks() {
        assert!(glob("feed:*", "feed:github"));
        assert!(glob("feed:*", "feed:"));
        assert!(!glob("feed:*", "cli"));
        assert!(glob("*hub", "feed:github"));
        assert!(glob("f??d:*b", "feed:github:b"));
        assert!(glob("*:*:*", "a:b:c"));
        assert!(!glob("*:*:*", "a:b"));
        assert!(glob("cli", "cli"));
        assert!(!glob("cli", "clip"));
        assert!(glob("", ""));
        assert!(glob("**", "x"));
        assert!(glob("***", ""));
        assert!(!glob("?", ""));
        assert!(glob("?", "🚀"));
        assert!(!glob("?", "ab"));
        assert!(glob("?é*🚀?", "aé中🚀!"));
        assert!(!glob("?é*🚀?", "aé中🚀"));
        assert!(glob("*a", "aa"));
        assert!(glob("a**b", "ab"));
        assert!(!glob("*a*a*a*a*b", "aaaaaaaaaaaaaaaaaaaaaaaa"));
        assert!(glob("*a*a*a*a*b", "aaaaaaaaaaaaaaaaaaaaaaaab"));
    }

    #[test]
    fn the_design_rule_forwards_new_feed_messages() {
        let rules = rules_from(
            r#"
            [[forward]]
            name = "triage-webhooks"
            match = { source = "feed:*", status = "new" }
            to = "bot:triage"
            set_status = "triage"
            "#,
        )
        .unwrap();
        let mut feed = message("feed:github", "Deploy failed");
        let event = route(&rules, &mut feed, false);
        assert_eq!(
            event,
            Some(HistoryEvent::Forwarded {
                to: Address::new(AddressKind::Bot, "triage"),
                rule: Some("triage-webhooks".into()),
            })
        );
        assert_eq!(feed.status, Status::Triage);
        assert_eq!(feed.subscribers, [Address::new(AddressKind::Bot, "triage")]);

        let mut cli = message("cli", "Deploy failed");
        assert_eq!(route(&rules, &mut cli, false), None);
        assert_eq!(cli.status, Status::Pending);
        assert!(cli.subscribers.is_empty());
    }

    #[test]
    fn every_condition_must_hold() {
        let rules = rules_from(
            r#"
            [[forward]]
            name = "ci"
            match = { label = "ci", sender = "hc", title = "(?i)^deploy" }
            to = "hc:t5"
            set_status = "pending"
            [[forward]]
            name = "rest"
            to = "bot:catchall"
            "#,
        )
        .unwrap();
        let mut deploy = message("cli", "DEPLOY failed");
        route(&rules, &mut deploy, false);
        assert_eq!(deploy.subscribers, [Address::new(AddressKind::Hc, "t5")]);
        assert_eq!(deploy.status, Status::Pending);

        let mut other = message("cli", "Build failed");
        route(&rules, &mut other, false);
        assert_eq!(
            other.subscribers,
            [Address::new(AddressKind::Bot, "catchall")]
        );
        assert_eq!(other.status, Status::Triage);
    }

    #[test]
    fn explicit_subscribers_skip_the_rules_unless_asked() {
        let rules = rules_from("[[forward]]\nname = \"all\"\nto = \"bot:triage\"").unwrap();
        let mut to_user = message("cli", "t");
        to_user.subscribers.push(Address::user());
        assert_eq!(route(&rules, &mut to_user, false), None);
        assert_eq!(to_user.status, Status::Pending);

        let mut to_bot = message("cli", "t");
        to_bot
            .subscribers
            .push(Address::new(AddressKind::Bot, "other"));
        assert_eq!(route(&rules, &mut to_bot, false), None);
        assert_eq!(to_bot.status, Status::Triage);

        let mut with_rules = message("cli", "t");
        with_rules.subscribers.push(Address::user());
        assert!(route(&rules, &mut with_rules, true).is_some());
        assert_eq!(with_rules.subscribers.len(), 2);

        let mut done = message("cli", "t");
        done.status = Status::Done;
        done.subscribers.push(Address::user());
        route(&rules, &mut done, false);
        assert_eq!(
            done.status,
            Status::Done,
            "an explicit status other than new stays"
        );
    }

    #[test]
    fn invalid_rules_are_refused() {
        let rule = |body: &str| rules_from(&format!("[[forward]]\nname = \"r\"\n{body}"));
        assert!(rule("to = \"bot\"").is_err());
        assert!(rule("to = \"mail:x\"").is_err());
        assert!(rule("to = \"bot:x\"\nset_status = \"new\"").is_err());
        assert!(rule("to = \"bot:x\"\nmatch = { title = \"(\" }").is_err());
        assert!(rule("to = \"bot:x\"\nmatch = { colour = \"red\" }").is_err());
        assert!(rule("to = \"bot:x\"\nmatch = { sender = \"mail\" }").is_err());
        assert!(
            rules_from(
                "[[forward]]\nname = \"r\"\nto = \"user\"\n[[forward]]\nname = \"r\"\nto = \"user\""
            )
            .is_err()
        );
    }
}

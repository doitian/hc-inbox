//! A feed's `title_template`, `body_template` and `url_template`: minijinja templates that
//! render a message's fields from its item.

use anyhow::{Context as _, Result};
use minijinja::value::Serde;
use minijinja::{Environment, UndefinedBehavior};
use serde_json::{Map, Value};

use crate::config::FeedConfig;

pub(super) const TITLE: &str = "title";
pub(super) const BODY: &str = "body";
pub(super) const URL: &str = "url";

/// The templates a feed sets, compiled, each named after the field it renders.
#[derive(Debug, Clone)]
pub(super) struct Templates {
    env: Environment<'static>,
}

impl Templates {
    pub(super) fn new(config: &FeedConfig) -> Result<Self> {
        let mut env = Environment::new();
        // A field some items lack, and fields below it, render empty rather than fail.
        env.set_undefined_behavior(UndefinedBehavior::Chainable);
        for (name, source) in [
            (TITLE, &config.title_template),
            (BODY, &config.body_template),
            (URL, &config.url_template),
        ] {
            if let Some(source) = source {
                env.add_template_owned(name, source.clone())
                    .with_context(|| format!("{name}_template"))?;
            }
        }
        Ok(Self { env })
    }

    /// The field rendered from `item`, whose top-level keys are variables and which is itself
    /// `item`. `None` when the feed has no such template or it fails on this item, so the
    /// caller falls back to what it would use without one.
    pub(super) fn render(&self, name: &str, item: &Value, source: &str) -> Option<String> {
        let template = self.env.get_template(name).ok()?;
        let mut vars = match item {
            Value::Object(map) => map.clone(),
            _ => Map::new(),
        };
        vars.insert("item".into(), item.clone());
        template
            .render(Serde(vars))
            .inspect_err(|err| tracing::warn!("{source}: {name}_template failed: {err:#}"))
            .ok()
    }
}

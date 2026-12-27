// Copyright (C) 2026 The Suhina contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The bot's state: review drafts, which issue a post became, interactions already handled,
//! `/bug`'s rate limit, waiting reminders, and later account links (#6) and pending claims (#7).
//! One Durable Object instance holds it all, so a read always sees the last write, wherever the
//! request arrives; KV could not promise that.
//!
//! The worker talks to it with JSON calls on a made-up URL: `/get {key}`, `/put {key, value,
//! ttl_seconds?, due_at?}`, `/delete {key}`, `/list {key}` (every value whose key starts with it)
//! and `/claim {key, value, ttl_seconds}`. `/claim` stores the value only if the key is free and answers 409 when it is taken: a check and a reservation in
//! one call. A Durable Object handles one request at a time and its storage calls hold other
//! requests back until they finish (input gates), so two claims of the same key cannot both win.
//!
//! Values may expire. An expired value reads as missing, and an alarm set for the earliest expiry
//! deletes every expired value, so nothing outlives its time because no one asked for it again.
//!
//! The same alarm sends the reminders whose `due_at` has come. A reminder leaves the storage only
//! once Discord has taken it: after a failure it is tried again later (`reminder::retry_ms`), so
//! an outage delays it and never loses it.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use suhina_bot_core::reminder::{self, Reminder};
use worker::{
    Date, DurableObject, Env, ListOptions, Request, Response, Result, State, Storage,
    console_error, durable_object,
};

use crate::discord_api::Discord;
use crate::settings;
use crate::store::REMINDERS;

/// Most reminders sent in one alarm: each is a request, and the Free plan allows 50 in one run.
/// The rest go in the next alarm, which is set at once.
const MOST_SENT: usize = 20;

#[durable_object]
pub struct BotState {
    state: State,
    env: Env,
}

#[derive(Serialize, Deserialize)]
struct Stored {
    value: Value,
    /// Milliseconds since the epoch, or none for a value that never expires.
    expires_at: Option<u64>,
    /// When the alarm sends it, for a reminder; milliseconds since the epoch.
    #[serde(default)]
    due_at: Option<u64>,
}

impl Stored {
    fn live(&self, now: u64) -> bool {
        self.expires_at.is_none_or(|at| at > now)
    }
}

#[derive(Deserialize)]
struct Call {
    key: String,
    #[serde(default)]
    value: Value,
    ttl_seconds: Option<u64>,
    due_at: Option<u64>,
}

/// Keys are short, plain names such as `link:<discord id>`.
fn valid_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= 200 && key.chars().all(|c| c.is_ascii_graphic())
}

fn now() -> u64 {
    Date::now().as_millis()
}

impl BotState {
    async fn read(&self, storage: &Storage, key: &str) -> Result<Option<Stored>> {
        let stored: Option<Stored> = storage.get(key).await?;
        match stored {
            Some(stored) if stored.live(now()) => Ok(Some(stored)),
            Some(_) => {
                storage.delete(key).await?;
                Ok(None)
            }
            None => Ok(None),
        }
    }

    async fn write(&self, storage: &Storage, call: Call) -> Result<()> {
        let expires_at = call
            .ttl_seconds
            .map(|ttl| now().saturating_add(ttl.saturating_mul(1000)));
        storage
            .put(
                &call.key,
                Stored {
                    value: call.value,
                    expires_at,
                    due_at: call.due_at,
                },
            )
            .await?;
        if let Some(at) = expires_at.into_iter().chain(call.due_at).min() {
            self.alarm_by(storage, at).await?;
        }
        Ok(())
    }

    /// Every live value whose key starts with `prefix`, with its key.
    async fn list(&self, storage: &Storage, prefix: &str) -> Result<Vec<(String, Stored)>> {
        let found = storage
            .list_with_options(ListOptions::new().prefix(prefix))
            .await?;
        let now = now();
        Ok(entries(&found)
            .into_iter()
            .filter(|(_, stored)| stored.live(now))
            .collect())
    }

    /// Sends the reminders that are due.
    async fn send_reminders(&self, storage: &Storage) -> Result<()> {
        let now = now();
        let mut due = self.list(storage, REMINDERS).await?;
        due.retain(|(_, stored)| stored.due_at.is_some_and(|at| at <= now));
        due.sort_by_key(|(_, stored)| stored.due_at);
        for (key, stored) in due.into_iter().take(MOST_SENT) {
            let failed = match self.send(&stored.value).await {
                Ok(()) => {
                    storage.delete(&key).await?;
                    continue;
                }
                Err(error) => {
                    console_error!("{key}: {error}");
                    stored
                        .value
                        .get("failed")
                        .and_then(Value::as_u64)
                        .and_then(|failed| u32::try_from(failed).ok())
                        .unwrap_or(0)
                        .saturating_add(1)
                }
            };
            // Cancelled while Discord was being asked: it must not come back.
            let Some(mut stored) = self.read(storage, &key).await? else {
                continue;
            };
            if let Some(value) = stored.value.as_object_mut() {
                value.insert("failed".to_owned(), failed.into());
            }
            stored.due_at = Some(now.saturating_add(reminder::retry_ms(failed)));
            storage.put(&key, stored).await?;
        }
        Ok(())
    }

    async fn send(&self, value: &Value) -> Result<()> {
        let reminder: Reminder = serde_json::from_value(value.clone())
            .map_err(|_| worker::Error::RustError("the stored reminder cannot be read".into()))?;
        let repository = settings::require(&self.env, "GITHUB_REPOSITORY")?;
        Discord::new(&self.env)
            .post(&reminder.channel, &reminder.message(&repository))
            .await
            .map(|_| ())
    }

    /// The alarm rings no later than `at`.
    async fn alarm_by(&self, storage: &Storage, at: u64) -> Result<()> {
        let current = storage.get_alarm().await?;
        let at = i64::try_from(at).unwrap_or(i64::MAX);
        if current.is_none_or(|current| current > at) {
            let offset =
                u64::try_from(at.saturating_sub(i64::try_from(now()).unwrap_or(0))).unwrap_or(0);
            storage.set_alarm(Duration::from_millis(offset)).await?;
        }
        Ok(())
    }
}

/// The keys and values of a storage listing; what is not a `Stored` is left out.
fn entries(found: &worker::js_sys::Map) -> Vec<(String, Stored)> {
    found
        .entries()
        .into_iter()
        .filter_map(|entry| {
            let pair = worker::js_sys::Array::from(&entry.ok()?);
            let stored = serde_wasm_bindgen::from_value(pair.get(1)).ok()?;
            Some((pair.get(0).as_string()?, stored))
        })
        .collect()
}

impl DurableObject for BotState {
    fn new(state: State, env: Env) -> Self {
        Self { state, env }
    }

    async fn fetch(&self, mut req: Request) -> Result<Response> {
        let call: Call = match req.json().await {
            Ok(call) => call,
            Err(_) => return Response::error("Bad call", 400),
        };
        if !valid_key(&call.key) {
            return Response::error("Bad key", 400);
        }
        let storage = self.state.storage();
        match req.path().as_str() {
            "/get" => match self.read(&storage, &call.key).await? {
                Some(stored) => Response::from_json(&stored.value),
                None => Response::from_json(&Value::Null),
            },
            "/put" => {
                self.write(&storage, call).await?;
                Response::empty()
            }
            "/claim" => {
                if call.ttl_seconds.is_none() {
                    return Response::error("A claim needs ttl_seconds", 400);
                }
                if self.read(&storage, &call.key).await?.is_some() {
                    return Response::error("Taken", 409);
                }
                self.write(&storage, call).await?;
                Response::empty()
            }
            "/list" => {
                let values: Vec<Value> = self
                    .list(&storage, &call.key)
                    .await?
                    .into_iter()
                    .map(|(_, stored)| stored.value)
                    .collect();
                Response::from_json(&values)
            }
            "/delete" => {
                storage.delete(&call.key).await?;
                Response::empty()
            }
            _ => Response::error("Unknown call", 404),
        }
    }

    /// Deletes every expired value, sends the reminders that are due and sets the alarm for the
    /// next expiry or reminder.
    async fn alarm(&self) -> Result<Response> {
        let storage = self.state.storage();
        let now = now();
        let expired: Vec<String> = entries(&storage.list().await?)
            .into_iter()
            .filter(|(_, stored)| !stored.live(now))
            .map(|(key, _)| key)
            .collect();
        for chunk in expired.chunks(128) {
            storage.delete_multiple(chunk.to_vec()).await?;
        }
        self.send_reminders(&storage).await?;
        // Read again: a reminder that failed has a new time, and one that did not fit in this
        // run is due already, so the next alarm rings at once.
        let next = entries(&storage.list().await?)
            .into_iter()
            .filter_map(|(_, stored)| stored.expires_at.into_iter().chain(stored.due_at).min())
            .min();
        if let Some(at) = next {
            self.alarm_by(&storage, at).await?;
        }
        Response::empty()
    }
}

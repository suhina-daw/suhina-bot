// Copyright (C) 2026 The Suhina contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! `/remind`: sets, lists and cancels reminders. Core decides (`core::reminder`), the Durable
//! Object keeps them and its alarm sends them (src/state.rs).

use suhina_bot_core::access::Access;
use suhina_bot_core::interaction::Interaction;
use suhina_bot_core::reminder::{self, Reminder, Request, Task};
use worker::{Date, Env, Result, console_error};

use crate::discord_api::Discord;
use crate::github::GitHub;
use crate::settings;
use crate::store::{Store, random_key, reminder_key};

/// The answer to the command, which only its user sees.
pub async fn answer(env: &Env, interaction: &Interaction, access: Access) -> Result<String> {
    let repository = settings::require(env, "GITHUB_REPOSITORY")?;
    match reminder::read(interaction, access, &repository) {
        Err(problem) => Ok(problem.to_owned()),
        Ok(Task::Add(request)) => add(env, request, &repository).await,
        Ok(Task::List { whose }) => {
            let all = Store::new(env)?.reminders().await?;
            Ok(reminder::list(all, whose.as_deref(), &repository))
        }
        Ok(Task::Cancel { id, whose }) => {
            let store = Store::new(env)?;
            let key = reminder_key(&id);
            match store.get::<Reminder>(&key).await? {
                Some(reminder) if reminder.belongs_to(whose.as_deref()) => {
                    store.delete(&key).await?;
                    Ok(reminder::cancelled(&reminder))
                }
                _ => Ok(reminder::not_yours().to_owned()),
            }
        }
    }
}

async fn add(env: &Env, request: Request, repository: &str) -> Result<String> {
    let item = match request.item {
        Some(number) => match GitHub::new(env)?.item(number).await? {
            Some(item) => Some(item),
            None => return Ok(reminder::no_item(number)),
        },
        None => None,
    };
    let reminder = match request.plan(random_key()?, item, Date::now().as_millis()) {
        Ok(reminder) => reminder,
        Err(problem) => return Ok(problem),
    };
    let store = Store::new(env)?;
    if store.reminders().await?.len() >= reminder::MOST {
        return Ok(reminder::FULL.to_owned());
    }
    // Kept first, then announced: the channel never hears of a reminder that was not kept. When
    // the bot cannot write there, it is better to know now than on the day.
    store.put_reminder(&reminder).await?;
    let announced = Discord::new(env)
        .send_message(&reminder.channel, &reminder.announcement(repository))
        .await;
    if let Err(error) = announced {
        console_error!("announcing a reminder: {error}");
        store.delete(&reminder_key(&reminder.id)).await?;
        return Ok(reminder::cannot_post(&reminder.channel));
    }
    Ok(reminder.confirmation())
}

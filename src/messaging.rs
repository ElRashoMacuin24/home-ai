use crate::config::LlmConfig;
use anyhow::{ensure, Context, Result};
use futures_util::StreamExt;
use home_ai_llm::{Backend, CompletionEvent, CompletionRequest, LlamaCppBackend};
use reqwest::{Client, RequestBuilder};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use std::{path::Path, time::Duration};
use tokio::time::{sleep, timeout};

const DISCORD: &str = "https://discord.com/api/v10";
const TELEGRAM: &str = "https://api.telegram.org";
const MAX_TEXT_BYTES: usize = 2_000;
const MAX_JSON_BYTES: usize = 512 * 1024;
const CHAT_CAPABILITIES: &str = "This chat can answer with text. When a request needs access to a device, a web browser, a room screen, files, or another chat, explain that capability is unavailable here. Only confirm actions that actually happened.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    discord: Option<DiscordSettings>,
    telegram: Option<TelegramSettings>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DiscordSettings {
    channel_id: String,
    user_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TelegramSettings {
    chat_id: i64,
    user_ids: Vec<i64>,
}

impl Settings {
    fn load(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path)
            .with_context(|| format!("read message settings {}", path.display()))?;
        let settings: Self = serde_json::from_slice(&bytes).context("parse message settings")?;
        ensure!(
            settings.discord.is_some() || settings.telegram.is_some(),
            "Configure at least one messaging bot"
        );
        if let Some(discord) = &settings.discord {
            let valid_id = |id: &str| message_id(id).is_some();
            ensure!(
                valid_id(&discord.channel_id)
                    && (1..=8).contains(&discord.user_ids.len())
                    && discord.user_ids.iter().all(|id| valid_id(id)),
                "Discord needs a channel ID and one to eight valid user IDs"
            );
        }
        if let Some(telegram) = &settings.telegram {
            ensure!(
                telegram.chat_id != 0
                    && (1..=8).contains(&telegram.user_ids.len())
                    && telegram.user_ids.iter().all(|id| *id > 0),
                "Telegram needs a chat ID and one to eight valid user IDs"
            );
        }
        Ok(settings)
    }
}

pub(crate) async fn run(config: &LlmConfig, path: &Path) -> Result<()> {
    let settings = Settings::load(path)?;
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(32))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!(
            "DiscordBot (http://localhost, ",
            env!("CARGO_PKG_VERSION"),
            ")"
        ))
        .build()?;
    let assistant = Assistant {
        model: LlamaCppBackend::new(&config.endpoint)?,
        config,
    };
    assistant
        .model
        .health()
        .await
        .context("Start the fast local model first")?;
    let discord = settings
        .discord
        .map(|settings| Discord::new(client.clone(), settings))
        .transpose()?;
    let telegram = settings
        .telegram
        .map(|settings| Telegram::new(client, settings))
        .transpose()?;
    tokio::select! {
        result = async {
            tokio::try_join!(
                async {
                    match discord {
                        Some(mut bot) => bot.listen(&assistant).await,
                        None => Ok(()),
                    }
                },
                async {
                    match telegram {
                        Some(mut bot) => bot.listen(&assistant).await,
                        None => Ok(()),
                    }
                }
            )?;
            Ok(())
        } => result,
        signal = tokio::signal::ctrl_c() => Ok(signal?),
    }
}

struct Assistant<'a> {
    model: LlamaCppBackend,
    config: &'a LlmConfig,
}

impl Assistant<'_> {
    async fn reply(&self, text: &str) -> String {
        if text.len() > MAX_TEXT_BYTES {
            return "Please keep your request under 2,000 bytes.".into();
        }
        match timeout(Duration::from_secs(40), self.complete(text)).await {
            Ok(Ok(reply)) => reply,
            _ => "The local assistant couldn't finish that reply. Try again in a moment.".into(),
        }
    }

    async fn complete(&self, text: &str) -> Result<String> {
        let prompt = if let Some(offset) = self.config.prefix.find("<|im_end|>") {
            let mut prompt = self.config.render_prompt(text);
            prompt.insert_str(offset, &format!("\n{CHAT_CAPABILITIES}"));
            prompt
        } else {
            self.config
                .render_prompt(&format!("{CHAT_CAPABILITIES}\n\n{text}"))
        };
        let mut stream = self
            .model
            .complete(CompletionRequest {
                prompt,
                max_tokens: 300,
                cache_prompt: false,
                slot: None,
                stop: self.config.stop.clone(),
            })
            .await?;
        let mut reply = String::new();
        while let Some(event) = stream.next().await {
            match event? {
                CompletionEvent::Text(chunk) => {
                    reply.push_str(&chunk);
                    if reply.len() >= MAX_TEXT_BYTES {
                        break;
                    }
                }
                CompletionEvent::Finished(_) => break,
            }
        }
        reply.truncate(reply.floor_char_boundary(MAX_TEXT_BYTES));
        let reply = reply.trim();
        ensure!(!reply.is_empty(), "Empty model reply");
        Ok(reply.to_owned())
    }
}

struct Discord {
    client: Client,
    settings: DiscordSettings,
    auth: reqwest::header::HeaderValue,
    base: String,
}

#[derive(Deserialize)]
struct DiscordUser {
    id: String,
    #[serde(default)]
    bot: bool,
}

#[derive(Deserialize)]
struct DiscordMessage {
    id: String,
    channel_id: String,
    author: DiscordUser,
    #[serde(default)]
    content: String,
}

impl Discord {
    fn new(client: Client, settings: DiscordSettings) -> Result<Self> {
        let token = bot_token("HOME_AI_DISCORD_TOKEN")?;
        let mut auth = reqwest::header::HeaderValue::from_str(&format!("Bot {token}"))
            .context("Invalid Discord bot token")?;
        auth.set_sensitive(true);
        Ok(Self {
            client,
            settings,
            auth,
            base: DISCORD.into(),
        })
    }

    fn messages_url(&self) -> String {
        format!(
            "{}/channels/{}/messages",
            self.base, self.settings.channel_id
        )
    }

    fn prompt<'a>(&self, message: &'a DiscordMessage, bot: &DiscordUser) -> Option<&'a str> {
        if message.channel_id != self.settings.channel_id
            || message.author.bot
            || message.author.id == bot.id
            || !self.settings.user_ids.contains(&message.author.id)
        {
            return None;
        }
        let text = message.content.trim();
        let prompt = text
            .strip_prefix(&format!("<@{}>", bot.id))
            .or_else(|| text.strip_prefix(&format!("<@!{}>", bot.id)))?
            .trim();
        (!prompt.is_empty()).then_some(prompt)
    }

    async fn listen(&mut self, assistant: &Assistant<'_>) -> Result<()> {
        let bot: DiscordUser = json_response(
            self.client
                .get(format!("{}/users/@me", self.base))
                .header(reqwest::header::AUTHORIZATION, self.auth.clone()),
            "Discord identity",
        )
        .await?;
        ensure!(
            bot.bot && message_id(&bot.id).is_some(),
            "Discord requires a bot account"
        );
        let url = self.messages_url();
        let existing: Vec<DiscordMessage> = json_response(
            self.client
                .get(&url)
                .header(reqwest::header::AUTHORIZATION, self.auth.clone())
                .query(&[("limit", "1")]),
            "Discord channel",
        )
        .await?;
        let mut cursor = existing
            .iter()
            .filter_map(|item| message_id(&item.id))
            .max()
            .unwrap_or(0);
        eprintln!("Discord ready. Mention the bot in the configured channel.");
        let mut backoff = Backoff::new(Duration::from_secs(2));
        loop {
            let params = [("after", cursor.to_string()), ("limit", "25".into())];
            let incoming: Result<Vec<DiscordMessage>> = json_response(
                self.client
                    .get(&url)
                    .header(reqwest::header::AUTHORIZATION, self.auth.clone())
                    .query(&params),
                "Discord receive",
            )
            .await;
            match incoming {
                Ok(mut messages) => {
                    messages.sort_unstable_by_key(|item| message_id(&item.id));
                    for message in messages {
                        let Some(id) = message_id(&message.id).filter(|id| *id > cursor) else {
                            continue;
                        };
                        cursor = id;
                        if let Some(prompt) = self.prompt(&message, &bot) {
                            let reply = assistant.reply(prompt).await;
                            let request = self
                                .client
                                .post(&url)
                                .header(reqwest::header::AUTHORIZATION, self.auth.clone())
                                .json(&json!({
                                    "content": reply,
                                    "message_reference": {"message_id": message.id},
                                    "allowed_mentions": {"parse": [], "replied_user": false}
                                }));
                            if let Err(error) =
                                json_response::<Value>(request, "Discord reply").await
                            {
                                tracing::warn!(%error, "could not deliver a Discord reply");
                            }
                        }
                    }
                    backoff.succeeded();
                    sleep(backoff.delay).await;
                }
                Err(error) => backoff.failed(error).await,
            }
        }
    }
}

struct Telegram {
    client: Client,
    settings: TelegramSettings,
    endpoint: String,
}

#[derive(Deserialize)]
struct TelegramResponse<T> {
    ok: bool,
    result: Option<T>,
}

#[derive(Deserialize)]
struct TelegramUpdate {
    update_id: i64,
    message: Option<TelegramMessage>,
}

#[derive(Deserialize)]
struct TelegramMessage {
    message_id: i64,
    chat: TelegramChat,
    from: Option<TelegramUser>,
    text: Option<String>,
}

#[derive(Deserialize)]
struct TelegramChat {
    id: i64,
}

#[derive(Deserialize)]
struct TelegramUser {
    id: i64,
    is_bot: bool,
    username: Option<String>,
}

impl Telegram {
    fn new(client: Client, settings: TelegramSettings) -> Result<Self> {
        let token = bot_token("HOME_AI_TELEGRAM_TOKEN")?;
        ensure!(
            token
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b':' | b'-' | b'_')),
            "Invalid Telegram bot token"
        );
        Ok(Self {
            client,
            settings,
            endpoint: format!("{TELEGRAM}/bot{token}"),
        })
    }

    async fn request<T: DeserializeOwned>(&self, method: &str, body: Value) -> Result<T> {
        let result: TelegramResponse<T> = json_response(
            self.client
                .post(format!("{}/{method}", self.endpoint))
                .json(&body),
            "Telegram API",
        )
        .await?;
        ensure!(result.ok, "Telegram rejected the bot request");
        result.result.context("Telegram returned no result")
    }

    fn prompt<'a>(&self, message: &'a TelegramMessage, username: &str) -> Option<&'a str> {
        let user = message.from.as_ref()?;
        if message.chat.id != self.settings.chat_id
            || user.is_bot
            || !self.settings.user_ids.contains(&user.id)
        {
            return None;
        }
        let text = message.text.as_deref()?.trim();
        let (command, prompt) = text.split_once(char::is_whitespace)?;
        let targeted = command
            .strip_prefix("/ask@")
            .is_some_and(|name| name.eq_ignore_ascii_case(username));
        let prompt = prompt.trim();
        ((command == "/ask" || targeted) && !prompt.is_empty()).then_some(prompt)
    }

    async fn listen(&mut self, assistant: &Assistant<'_>) -> Result<()> {
        let bot: TelegramUser = self.request("getMe", json!({})).await?;
        let username = bot
            .username
            .filter(|_| bot.is_bot)
            .context("Telegram requires a bot account")?;
        let existing: Vec<TelegramUpdate> = self
            .request(
                "getUpdates",
                json!({
                    "offset": -1, "limit": 1, "allowed_updates": ["message"]
                }),
            )
            .await?;
        let mut cursor = existing
            .last()
            .map_or(0, |update| update.update_id.saturating_add(1));
        eprintln!("Telegram ready. Use /ask in the configured chat.");
        let mut backoff = Backoff::new(Duration::from_secs(1));
        loop {
            let incoming = self
                .request::<Vec<TelegramUpdate>>(
                    "getUpdates",
                    json!({
                        "offset": cursor, "limit": 25, "timeout": 20, "allowed_updates": ["message"]
                    }),
                )
                .await;
            match incoming {
                Ok(mut updates) => {
                    updates.sort_unstable_by_key(|item| item.update_id);
                    for update in updates {
                        if update.update_id < cursor {
                            continue;
                        }
                        cursor = update.update_id.saturating_add(1);
                        let Some(message) = update.message else {
                            continue;
                        };
                        if let Some(prompt) = self.prompt(&message, &username) {
                            let reply = assistant.reply(prompt).await;
                            let body = json!({
                                "chat_id": self.settings.chat_id, "text": reply,
                                "reply_parameters": {"message_id": message.message_id},
                                "link_preview_options": {"is_disabled": true}
                            });
                            if let Err(error) = self.request::<Value>("sendMessage", body).await {
                                tracing::warn!(%error, "could not deliver a Telegram reply");
                            }
                        }
                    }
                    backoff.succeeded();
                }
                Err(error) => backoff.failed(error).await,
            }
        }
    }
}

struct Backoff {
    initial: Duration,
    delay: Duration,
}

impl Backoff {
    fn new(initial: Duration) -> Self {
        Self {
            initial,
            delay: initial,
        }
    }

    fn succeeded(&mut self) {
        self.delay = self.initial;
    }

    async fn failed(&mut self, error: anyhow::Error) {
        tracing::warn!(%error, "messaging poll failed");
        sleep(self.delay).await;
        self.delay = (self.delay * 2).min(Duration::from_secs(60));
    }
}

fn bot_token(name: &str) -> Result<String> {
    let token =
        std::env::var(name).with_context(|| format!("Set the {name} environment variable"))?;
    ensure!(
        !token.trim().is_empty(),
        "Set the {name} environment variable"
    );
    Ok(token.trim().to_owned())
}

fn message_id(text: &str) -> Option<u64> {
    text.parse::<u64>()
        .ok()
        .filter(|id| *id > 0 && id.to_string() == text)
}

async fn json_response<T: DeserializeOwned>(request: RequestBuilder, operation: &str) -> Result<T> {
    // Telegram places the token in the URL, so remove URLs from errors.
    let mut response = request
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .with_context(|| format!("{operation} failed"))?;
    ensure!(
        response.status().is_success(),
        "{operation} returned HTTP {}",
        response.status()
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        ensure!(
            chunk.len() <= MAX_JSON_BYTES - bytes.len(),
            "{operation} response was too large"
        );
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("{operation} returned invalid data"))
}

#[cfg(test)]
#[path = "messaging_tests.rs"]
mod tests;

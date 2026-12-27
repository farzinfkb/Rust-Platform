//! What people see of the bot itself: its name, descriptions and picture.
//!
//! Telegram allows these changes rarely, the name above all, and may ask for a wait of hours: that is
//! [`TelegramError::RateLimited`] at once. A wait within [`BotClient::with_max_retry_wait`] is waited out
//! first, so set that low where a person waits for the answer.

use serde::Deserialize;
use serde_json::{Value, json};

use super::{BotClient, TelegramError};
use crate::multipart::Multipart;

#[derive(Deserialize)]
struct BotName {
    name: String,
}

#[derive(Deserialize)]
struct BotDescription {
    description: String,
}

#[derive(Deserialize)]
struct BotShortDescription {
    short_description: String,
}

/// The parameters of a call about one language, or about the default for all others.
fn localized(mut params: Value, language_code: Option<&str>) -> Value {
    if let Some(l) = language_code {
        params["language_code"] = l.into();
    }
    params
}

impl BotClient {
    /// The name shown to people with this language: its own, else the default one.
    pub async fn get_my_name(&self, language_code: Option<&str>) -> Result<String, TelegramError> {
        let p = localized(json!({}), language_code);
        Ok(self.call::<BotName>("getMyName", &p).await?.name)
    }

    /// Sets the name, at most 64 characters. `language_code` (two letters) `None` sets the default for every
    /// language without a name of its own. An empty name removes the one of that language; the default
    /// name cannot be empty.
    pub async fn set_my_name(
        &self,
        name: &str,
        language_code: Option<&str>,
    ) -> Result<(), TelegramError> {
        let p = localized(json!({"name": name}), language_code);
        self.call::<bool>("setMyName", &p).await.map(|_| ())
    }

    /// The text of an empty chat with the bot, for this language or by default.
    pub async fn get_my_description(
        &self,
        language_code: Option<&str>,
    ) -> Result<String, TelegramError> {
        let p = localized(json!({}), language_code);
        let answer = self.call::<BotDescription>("getMyDescription", &p).await?;
        Ok(answer.description)
    }

    /// Sets the text of an empty chat with the bot, at most 512 characters. Languages work as in
    /// [`BotClient::set_my_name`]; an empty text removes the one of that language, or the default.
    pub async fn set_my_description(
        &self,
        description: &str,
        language_code: Option<&str>,
    ) -> Result<(), TelegramError> {
        let p = localized(json!({"description": description}), language_code);
        self.call::<bool>("setMyDescription", &p).await.map(|_| ())
    }

    /// The text on the bot's profile page and in shared links to it, for this language or by default.
    pub async fn get_my_short_description(
        &self,
        language_code: Option<&str>,
    ) -> Result<String, TelegramError> {
        let p = localized(json!({}), language_code);
        let answer = self
            .call::<BotShortDescription>("getMyShortDescription", &p)
            .await?;
        Ok(answer.short_description)
    }

    /// Sets the text on the bot's profile page and in shared links to it, at most 120 characters. Languages
    /// and an empty text work as in [`BotClient::set_my_description`].
    pub async fn set_my_short_description(
        &self,
        short_description: &str,
        language_code: Option<&str>,
    ) -> Result<(), TelegramError> {
        let p = localized(
            json!({"short_description": short_description}),
            language_code,
        );
        self.call::<bool>("setMyShortDescription", &p)
            .await
            .map(|_| ())
    }

    /// Replaces the bot's picture by a still one. `jpeg` is the content of a `.jpg` file: Telegram takes no
    /// other format here, and neither a `file_id` nor an address.
    pub async fn set_my_profile_photo(&self, jpeg: &[u8]) -> Result<(), TelegramError> {
        let photo = json!({"type": "static", "photo": "attach://picture"}).to_string();
        let form = || {
            let mut form = Multipart::new();
            form.text("photo", &photo);
            form.file("picture", "picture.jpg", "image/jpeg", jpeg);
            Ok(form.finish())
        };
        self.execute::<bool>("setMyProfilePhoto", form)
            .await
            .map(|_| ())
    }

    /// Removes the bot's picture.
    pub async fn remove_my_profile_photo(&self) -> Result<(), TelegramError> {
        self.call::<bool>("removeMyProfilePhoto", &json!({}))
            .await
            .map(|_| ())
    }
}

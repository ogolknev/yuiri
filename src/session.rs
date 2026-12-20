use crate::message::{Message, Role};
use crate::openai::{Model, OpenAi};
use anyhow::{Context, Result, ensure};

#[cfg(test)]
mod tests;

pub struct Session {
    provider: OpenAi,
    catalog: Vec<Model>,
    model: String,
    instructions: String,
    history: Vec<Message>,
}

impl Session {
    pub async fn start(
        provider: OpenAi,
        model: Option<String>,
        instructions: String,
    ) -> Result<Self> {
        let catalog = provider
            .models()
            .await
            .context("Не удалось получить модели ChatGPT")?;
        let selected = model.unwrap_or_else(|| catalog[0].slug.clone());
        check_model(&catalog, &selected)?;
        Ok(Self {
            provider,
            catalog,
            model: selected,
            instructions,
            history: Vec::new(),
        })
    }

    pub async fn ask(
        &mut self,
        prompt: String,
        display: impl FnMut(&str) -> Result<()>,
    ) -> Result<()> {
        let answer = self
            .provider
            .respond(
                &self.model,
                &self.instructions,
                &self.history,
                &prompt,
                display,
            )
            .await?;
        self.history.push(Message {
            role: Role::User,
            text: prompt,
        });
        self.history.push(Message {
            role: Role::Assistant,
            text: answer,
        });
        Ok(())
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn models(&self) -> &[Model] {
        &self.catalog
    }

    pub fn change_model(&mut self, slug: &str) -> Result<()> {
        check_model(&self.catalog, slug)?;
        self.model = slug.to_owned();
        Ok(())
    }
}

fn check_model(catalog: &[Model], slug: &str) -> Result<()> {
    ensure!(
        catalog.iter().any(|m| m.slug == slug),
        "Модель {slug} недоступна. Доступные модели: {}",
        catalog
            .iter()
            .map(|m| m.slug.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok(())
}

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;
use uuid::Uuid;

#[derive(Serialize, Deserialize)]
pub struct Accounts {
    pub host_id: String,
    pub active: Option<String>,
    pub entries: Vec<Account>,
}

#[derive(Serialize, Deserialize)]
pub struct Account {
    pub profile: Profile,
    pub tokens: Option<Tokens>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Profile {
    pub client_id: String,
    pub subject: String,
    pub email: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct Tokens {
    pub access_token: String,
    pub refresh_token: String,
    pub id_token: String,
    pub expires_at: u64,
    pub scope: String,
}

// Блокировка отдельного файла остаётся в силе при атомарной замене accounts.json.
pub struct Store {
    directory: PathBuf,
    _lock: File,
    pub accounts: Accounts,
}

impl Store {
    pub fn open(directory: &Path) -> Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)?;
        let metadata = directory.symlink_metadata()?;
        ensure!(
            metadata.is_dir() && metadata.permissions().mode() & 0o077 == 0,
            "Каталог {} должен быть доступен только владельцу",
            directory.display()
        );

        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(directory.join("accounts.lock"))?;
        lock.try_lock()
            .context("Не удалось заблокировать хранилище аккаунтов. Повторите позже")?;
        let path = directory.join("accounts.json");
        let exists = path.try_exists()?;
        let accounts = if exists {
            let metadata = path.symlink_metadata()?;
            ensure!(
                metadata.is_file() && metadata.permissions().mode() & 0o077 == 0,
                "Небезопасные права доступа к {}",
                path.display()
            );
            serde_json::from_reader(File::open(path)?)
                .context("Не удалось прочитать аккаунты ChatGPT")?
        } else {
            Accounts {
                host_id: Uuid::new_v4().urn().to_string(),
                active: None,
                entries: Vec::new(),
            }
        };
        let store = Self {
            directory: directory.to_owned(),
            _lock: lock,
            accounts,
        };
        if !exists {
            store.save()?;
        }
        Ok(store)
    }

    pub fn save(&self) -> Result<()> {
        let file = NamedTempFile::new_in(&self.directory)?;
        serde_json::to_writer(file.as_file(), &self.accounts)?;
        file.as_file().sync_all()?;
        file.persist(self.directory.join("accounts.json"))?;
        Ok(())
    }
}

impl Accounts {
    pub fn get(&self, client_id: &str) -> Option<&Account> {
        self.entries
            .iter()
            .find(|entry| entry.profile.client_id == client_id)
    }

    pub fn activate(&mut self, account: Account) -> Result<()> {
        let id = &account.profile.client_id;
        if let Some(previous) = self.get(id) {
            ensure!(
                previous.profile.subject == account.profile.subject,
                "Аккаунт ChatGPT не совпадает с сохранённым"
            );
        }
        self.active = Some(id.clone());
        self.entries.retain(|entry| &entry.profile.client_id != id);
        self.entries.push(account);
        Ok(())
    }
}

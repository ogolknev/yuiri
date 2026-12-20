use crate::openai::{OpenAi, Profile};
use crate::session::Session;
use anyhow::{Context, Result, bail};
use std::io::{self, BufRead, IsTerminal, Write};
use tokio::signal::ctrl_c;
use tokio::sync::mpsc;

const HELP: &str = "\
harness [--model ID] [--system ТЕКСТ]   Начать диалог
harness login                          Войти через ChatGPT или сменить аккаунт
harness logout                         Выйти из активного аккаунта

При первом запуске откроется браузер для входа через ChatGPT.
По умолчанию используется первая доступная модель. Системный промпт пуст.

/models       Показать доступные модели
/model ID     Сменить модель, сохранив диалог
/help         Показать справку
/exit         Закончить диалог
Ctrl+C        Остановить генерацию или выйти из режима ввода";

pub async fn run() -> Result<()> {
    let command = parse(std::env::args().skip(1))?;
    if matches!(command, Command::Help) {
        println!("{HELP}");
        return Ok(());
    }

    let mut provider = OpenAi::new()?;
    if matches!(command, Command::Logout) {
        provider.logout().await?;
        eprintln!("Вы вышли из ChatGPT.");
        return Ok(());
    }

    if matches!(command, Command::Login) || provider.active().is_none() {
        let profiles = provider.profiles()?;
        let selected = choose_account(&profiles, provider.active())?;
        eprintln!(
            "Ожидаю входа через ChatGPT в браузере. Разрешите приложению использовать подписку."
        );
        tokio::select! {
            result = provider.login(selected, open_browser) => result?,
            signal = ctrl_c() => return signal.map_err(Into::into),
        }
    }

    let account = provider.current_profile()?;
    eprintln!(
        "ChatGPT · {} · Используется лимит подписки",
        account.email.as_deref().unwrap_or(&account.subject)
    );
    if let Command::Chat {
        model,
        instructions,
    } = command
    {
        let session = tokio::select! {
            result = Session::start(provider, model, instructions) => result?,
            signal = ctrl_c() => return signal.map_err(Into::into),
        };
        chat(session).await?;
    }
    Ok(())
}

fn open_browser(url: &str) {
    if webbrowser::open(url).is_err() {
        eprintln!("Откройте в браузере для входа через ChatGPT\n{url}");
    }
}

enum Command {
    Chat {
        model: Option<String>,
        instructions: String,
    },
    Login,
    Logout,
    Help,
}

fn parse(mut args: impl Iterator<Item = String>) -> Result<Command> {
    let mut model = None;
    let mut instructions = String::new();
    let mut first = true;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "login" | "logout" if first => {
                if let Some(extra) = args.next() {
                    bail!("Лишний аргумент {extra} после {arg}");
                }
                return Ok(if arg == "login" {
                    Command::Login
                } else {
                    Command::Logout
                });
            }
            "--model" => model = Some(args.next().context("Укажите ID модели после --model")?),
            "--system" => instructions = args.next().context("Укажите текст после --system")?,
            _ => bail!("Неизвестный аргумент {arg}. Справка — harness --help"),
        }
        first = false;
    }
    Ok(Command::Chat {
        model,
        instructions,
    })
}

fn choose_account<'a>(
    profiles: &'a [Profile],
    active: Option<&str>,
) -> Result<Option<&'a Profile>> {
    if profiles.is_empty() {
        return Ok(None);
    }
    for (index, p) in profiles.iter().enumerate() {
        let current = if active == Some(&p.client_id) {
            "*"
        } else {
            " "
        };
        eprintln!(
            "{current} {}. {} ({})",
            index + 1,
            p.email.as_deref().unwrap_or(&p.subject),
            p.client_id
        );
    }
    eprint!("Номер аккаунта или Enter для нового аккаунта › ");
    let mut line = String::new();
    if io::stdin().read_line(&mut line)? == 0 {
        bail!("Вход отменён");
    }
    if line.trim().is_empty() {
        return Ok(None);
    }
    let number: usize = line.trim().parse().context("Неверный номер аккаунта")?;
    let index = number
        .checked_sub(1)
        .context("Номера аккаунтов начинаются с 1")?;
    Ok(Some(profiles.get(index).context("Нет такого аккаунта")?))
}

async fn chat(mut session: Session) -> Result<()> {
    let mut input = read_lines();
    let interactive = io::stdin().is_terminal();
    eprintln!("{} · /models · /model ID · /exit", session.model());
    loop {
        if interactive {
            eprint!("› ");
        }
        let line = tokio::select! {
            value = input.recv() => value.transpose()?,
            signal = ctrl_c() => { signal?; break; }
        };
        let Some(line) = line else { break };
        match line.trim() {
            "" => continue,
            "/exit" => break,
            "/help" => eprintln!("{HELP}"),
            "/models" => {
                for model in session.models() {
                    let mark = if model.slug == session.model() {
                        "*"
                    } else {
                        " "
                    };
                    eprintln!("{mark} {}  {}", model.slug, model.display_name);
                }
            }
            "/model" => eprintln!("{}", session.model()),
            cmd if cmd.starts_with("/model ") => match session.change_model(cmd[7..].trim()) {
                Ok(()) => eprintln!("Выбрана модель {}", session.model()),
                Err(error) => eprintln!("{error}"),
            },
            _ => {
                tokio::select! {
                    result = session.ask(line, display) => {
                        println!();
                        if let Err(error) = result {
                            eprintln!("Ошибка. {error:#}");
                        }
                    }
                    signal = ctrl_c() => {
                        signal?;
                        eprintln!("\nГенерация остановлена.");
                    }
                }
            }
        }
    }
    Ok(())
}

fn display(text: &str) -> Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(text.as_bytes())?;
    stdout.flush()?;
    Ok(())
}

// Блокирующее чтение в отдельном потоке позволяет выйти по Ctrl+C без ожидания Enter.
fn read_lines() -> mpsc::Receiver<io::Result<String>> {
    let (sender, receiver) = mpsc::channel(1);
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            if sender.blocking_send(line).is_err() {
                break;
            }
        }
    });
    receiver
}

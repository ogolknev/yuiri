mod cli;
mod message;
mod openai;
mod session;

use std::process::ExitCode;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match cli::run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Ошибка. {error:#}");
            ExitCode::FAILURE
        }
    }
}

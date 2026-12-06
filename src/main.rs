mod base64;
mod bot;
mod config;
mod crypto;
mod http;
mod json;
mod memory;
mod rpc;
mod scheduler;
mod signal;
mod store;
mod webui;

use std::process::ExitCode;

fn main() -> ExitCode {
    let mut once = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--once" => once = true,
            "-h" | "--help" => {
                println!("signal-bot-crawly [--once]\n\nConfigured by environment variables; see README.md.");
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("Unknown argument: {}", other);
                return ExitCode::from(2);
            }
        }
    }

    println!("=== Signal Bot Crawly ===");
    let config = match config::Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Configuration error: {}", e);
            return ExitCode::FAILURE;
        }
    };
    println!("Phone: {}", config.signal_phone);
    println!("Bot name: {}", config.bot_name);
    println!("Schedule: {:?}", config.schedule);
    println!("Model: {}", config.model);
    println!("Open WebUI: {}:{}", config.webui_host, config.webui_port);
    println!("signal-cli: {}", config.signal_cli);

    // A missing socket on a cold boot exits here; the service manager restarts us.
    let rpc = match rpc::Rpc::connect(&config.signal_cli, bot::TICK) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{}", e);
            return ExitCode::FAILURE;
        }
    };
    let mut bot = bot::Bot::new(config, rpc);
    let result = if once { bot.run_once() } else { bot.run() };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{}", e);
            ExitCode::FAILURE
        }
    }
}

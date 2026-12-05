#![forbid(unsafe_code)]

mod args;
mod commands;
mod download;
mod error;
mod handles;
mod help;
mod mentions;
mod names;
mod out;
mod render;
mod session;
mod slack;
mod store;
mod target;
mod token;

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Result<Vec<String>, _> = std::env::args_os().skip(1).map(|a| a.into_string()).collect();
    let json = args.iter().flatten().any(|a| a == "--json");
    let mut out = out::Out::new(json);
    let parsed = match args {
        Ok(args) => args::parse(&args),
        Err(_) => Err(error::Error::Usage("arguments must be UTF-8".into())),
    };
    let code = match parsed {
        Ok((global, command)) => {
            out.json = global.json;
            commands::run(&global, command, &mut out)
        }
        Err(error) => {
            out.error(&error, None, None);
            error.exit()
        }
    };
    out.finish();
    ExitCode::from(code)
}

//! wing — AI agent CLI.
#![allow(clippy::print_stdout)]
#![allow(clippy::print_stderr)]

use clap::{CommandFactory, Parser, error::ErrorKind};
use std::mem::discriminant;
use std::process::ExitCode;

use wing::cmd::argv::{EXIT_CODE_USAGE, decode_args};
use wing::cmd::{Cli, Command, dispatch};
use wing::stdio::{filter_unknown_args, is_stdio_mode};

#[tokio::main]
async fn main() -> ExitCode {
    // 流式前端的失败契约：下游关掉 stdout 就安静地死于 SIGPIPE（141），不是 panic。
    // 只在这里装一次，覆盖 clap 与 `dispatch` 下的所有写点；终端 owner（TUI）在
    // 自己的会话期换回 `SIG_IGN`。见 `util::sigpipe`。
    wing::util::sigpipe::restore_default();

    // Collect raw args as OS strings (`argv[1..]`) before anything else: a non-UTF-8 argument must yield a
    // diagnostic and a documented exit code, not a panic out of `std::env::args()` — caught here, ahead of
    // both the stdio filter and clap, so every path reports it the same way.
    let raw_args = match decode_args(std::env::args_os().skip(1)) {
        Ok(args) => args,
        Err(err) => {
            // stderr, never stdout: in stdio mode stdout is the protocol stream.
            eprintln!("wing error: {err}");
            return ExitCode::from(EXIT_CODE_USAGE);
        }
    };

    let filtered_args = is_stdio_mode(&raw_args).then(|| filter_unknown_args(raw_args.clone()));
    let first_args = filtered_args.as_deref().unwrap_or(&raw_args);
    let parse = |args: &[String]| {
        Cli::parse_from(std::iter::once("wing").chain(args.iter().map(String::as_str)))
    };
    let mut cli = parse(first_args);

    // A wake/watch prompt also triggers SDK filtering, which can drop a misspelled quota flag.
    if first_args.len() < raw_args.len()
        && !cli.is_stdio_mode()
        && let Some(command @ (Command::Wake(_) | Command::Watch(_))) = &cli.command
    {
        cli = verify_registration(parse(&raw_args), command).unwrap_or_else(|error| error.exit());
    }
    dispatch(cli).await
}

fn verify_registration(original: Cli, expected: &Command) -> Result<Cli, clap::Error> {
    if !original.is_stdio_mode()
        && original
            .command
            .as_ref()
            .is_some_and(|command| discriminant(command) == discriminant(expected))
    {
        return Ok(original);
    }

    Err(Cli::command().error(
        ErrorKind::ArgumentConflict,
        "argument filtering changed the command or input mode",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_a_changed_registration_command_or_mode() {
        let filtered = Cli::parse_from(["wing", "wake"]);
        let command = filtered.command.as_ref().unwrap();
        for argv in [
            &["wing", "watch"][..],
            &["wing", "-p", "ping", "wake"],
            &["wing"],
        ] {
            let error = verify_registration(Cli::parse_from(argv), command).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::ArgumentConflict);
            assert_eq!(error.exit_code(), i32::from(EXIT_CODE_USAGE));
        }
    }
}

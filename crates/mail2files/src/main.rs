//! The `mail2files` binary: the built-in target types and nothing else.

use std::process::ExitCode;

fn main() -> ExitCode {
    mail2files::app::main_with(mail2files::builtin_registry())
}

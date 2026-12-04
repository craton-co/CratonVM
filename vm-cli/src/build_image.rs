// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! `cratonvm build-image [-cp <path>] [-o <file>] [--compatible]
//! [--substrate <libcratonvm_substrate.a>] [--jdk <java-home>]
//! [--initialize-at-run-time=<class|package>,...] <main-class>`.
//!
//! Handled before any VM state exists: building an image boots no VM.

use std::path::PathBuf;

use cratonvm_aot::builder::{build, BuildOptions};
use cratonvm_types::compat::CompatibilityMode;

/// `Some(exit code)` when argv names the `build-image` subcommand.
pub(crate) fn maybe_run() -> Option<i32> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some("build-image") {
        return None;
    }
    Some(match parse(&args[2..]) {
        Ok(opts) => match build(&opts) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("Error: {e}");
                1
            }
        },
        Err(msg) => {
            eprintln!("Error: {msg}\nUsage: cratonvm build-image [-cp <path>] [-o <file>] [--compatible] [--substrate <lib>] [--jdk <java-home>] [--initialize-at-run-time=<class|package>,...] <main-class>");
            2
        }
    })
}

fn parse(args: &[String]) -> Result<BuildOptions, String> {
    let mut classpath = None;
    let mut output = None;
    let mut substrate = None;
    let mut mode = CompatibilityMode::JdkOnly;
    let mut main_class = None;
    let mut run_time = Vec::new();
    let mut jdk = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = |flag: &str| it.next().cloned().ok_or(format!("{flag} needs a value"));
        match a.as_str() {
            "-cp" | "-classpath" | "--class-path" => classpath = Some(value(a)?),
            "-o" => output = Some(PathBuf::from(value(a)?)),
            "--substrate" => substrate = Some(PathBuf::from(value(a)?)),
            "--jdk" => jdk = Some(PathBuf::from(value(a)?)),
            "--compatible" => mode = CompatibilityMode::Compatible,
            flag if flag.starts_with("--initialize-at-run-time=") => run_time.extend(
                flag["--initialize-at-run-time=".len()..]
                    .split(',')
                    .filter(|c| !c.is_empty())
                    .map(str::to_string),
            ),
            flag if flag.starts_with('-') => return Err(format!("unknown option {flag}")),
            class if main_class.is_none() => main_class = Some(class.to_string()),
            extra => return Err(format!("unexpected argument {extra}")),
        }
    }
    let main_class = main_class.ok_or("missing main class")?;
    // GraalVM's default: the lower-cased simple class name.
    let default_output = || {
        let simple = main_class.rsplit(['.', '/']).next().unwrap_or(&main_class);
        PathBuf::from(simple.to_lowercase())
    };
    Ok(BuildOptions {
        classpath: std::env::split_paths(&classpath.unwrap_or_else(|| ".".into())).collect(),
        output: output.unwrap_or_else(default_output),
        main_class,
        compatibility_mode: mode,
        substrate,
        initialize_at_run_time: run_time,
        jdk,
    })
}

#[cfg(test)]
mod tests;

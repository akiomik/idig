//! The README's `--help` output against that of the idig binary

use anyhow::{Context as _, Result, ensure};
use clap::{Command, CommandFactory as _};
use idig::Cli;
use pretty_assertions::assert_str_eq;
use std::process;

/// The README's heading of the section that holds only blocks of `--help`
/// output, one for each command
const HEADING: &str = "\n### Command Options\n";

/// Lists the arguments that lead to `command`, at `path`, and to each of its
/// subcommands, in the order that `--help` lists them
///
/// The `help` subcommand is left out, as clap adds it only when it parses.
fn command_paths(command: &Command, path: &[String]) -> Vec<Vec<String>> {
    let mut paths = vec![path.to_vec()];
    for subcommand in command.get_subcommands() {
        let mut subcommand_path = path.to_vec();
        subcommand_path.push(subcommand.get_name().to_owned());
        paths.extend(command_paths(subcommand, &subcommand_path));
    }
    paths
}

/// Returns what idig prints for `--help` after the arguments `path`
///
/// The output goes to a pipe, so it has no colours unless `CLICOLOR_FORCE`
/// asks for them, as CI does. Its width is fixed, as idig uses clap without
/// `wrap_help`, the feature that fits help to the terminal or to `COLUMNS`.
fn help(path: &[String]) -> Result<String> {
    let output = process::Command::new(env!("CARGO_BIN_EXE_idig"))
        .env_remove("CLICOLOR_FORCE")
        .args(path)
        .arg("--help")
        .output()?;
    ensure!(
        output.status.success(),
        "idig {path:?} --help failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

/// Returns the code blocks in the README's section under [`HEADING`]
fn readme_blocks() -> Result<Vec<&'static str>> {
    let (_, rest) = include_str!("../README.md")
        .split_once(HEADING)
        .context("the README has no section for the command options")?;
    let section = ["\n## ", "\n### "]
        .iter()
        .filter_map(|heading| rest.split_once(heading))
        .map(|(section, _)| section)
        .min_by_key(|section| section.len())
        .unwrap_or(rest);
    Ok(section.split("```\n").skip(1).step_by(2).collect())
}

/// The README shows the `--help` output of every command as it is, and in the
/// order that `--help` lists them (#247)
///
/// To mend a failure, copy the output of the command's `--help` into the
/// README.
#[test]
fn test_readme_shows_the_help_of_every_command() -> Result<()> {
    let expected = command_paths(&Cli::command(), &[])
        .iter()
        .map(|path| help(path))
        .collect::<Result<Vec<_>>>()?;

    // Compared as one text, so that the diff also shows a block that is
    // missing or left over.
    let separator = "\n----\n\n";
    assert_str_eq!(readme_blocks()?.join(separator), expected.join(separator));
    Ok(())
}

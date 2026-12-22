use clap::Command;
use std::fmt::Write;

// Clap propagates global arguments before building each subcommand. Keep
// them parseable at every depth, with one reference list at the top level.
fn compact_help(cmd: Command) -> Command {
    cmd.mut_args(|arg| {
        if arg.is_global_set() {
            arg.hide(true)
        } else {
            arg
        }
    })
    .mut_subcommands(|sub| sub.defer(compact_help))
    .before_help("See 'anneal --help' for global options.")
}

// Only the order and grouping live here. Clap owns names, aliases and descriptions.
const GROUPS: &[(&str, &str)] = &[
    ("Get started", "describe guide init doctor audit"),
    ("Daily work", "plan verify test check build run watch dev"),
    (
        "Explore the graph",
        "owners deps rdeps impact affected tests-for coverage why",
    ),
    (
        "Review verification",
        "status failures retry history baseline why-not",
    ),
    ("Inspect builds", "outputs inspect diff explain"),
    ("Generated files", "setup gen stage materialize"),
    ("Configuration", "config rules toolchain libraries"),
    (
        "Runtime and cache",
        "resources cache sense reproducibility scenario",
    ),
];

pub(super) fn root(cmd: Command) -> Command {
    let header = cmd.get_styles().get_header();
    let literal = cmd.get_styles().get_literal();
    let mut short = String::new();
    let mut long = String::new();
    for &(title, names) in GROUPS {
        writeln!(short, "{header}{title:<21}{header:#} {names}").unwrap();
        writeln!(long, "{header}{title}:{header:#}").unwrap();
        for name in names.split_whitespace() {
            let sub = cmd.find_subcommand(name).expect("registered command");
            write!(
                long,
                "  {literal}{name:<16}{literal:#} {}",
                sub.get_about().unwrap().ansi()
            )
            .unwrap();
            let aliases: Vec<_> = sub.get_visible_aliases().collect();
            if !aliases.is_empty() {
                write!(long, " [aliases: {}]", aliases.join(", ")).unwrap();
            }
            long.push('\n');
        }
        long.push('\n');
    }
    short.push_str("\nSee 'anneal --help' for all options, or 'anneal help <command>' for usage.");
    long.push_str("Run 'anneal help <command>' for usage and options.");
    cmd.mut_args(|arg| arg.hide_short_help(true))
        .mut_subcommands(|sub| sub.defer(compact_help))
        .help_template(
            "{about-section}\n{usage-heading} {usage}\n\n{before-help}Options:\n{options}",
        )
        .before_help(short)
        .before_long_help(long)
}

#[test]
fn every_command_appears_in_one_help_group() {
    use clap::CommandFactory;
    let mut cmd = crate::Cli::command();
    let mut actual: Vec<_> = cmd.get_subcommands().map(Command::get_name).collect();
    let mut grouped: Vec<_> = GROUPS
        .iter()
        .flat_map(|(_, names)| names.split_whitespace())
        .collect();
    actual.sort_unstable();
    grouped.sort_unstable();
    assert_eq!(actual, grouped);
    let short = cmd.render_help().to_string();
    let long = cmd.render_long_help().to_string();
    assert!(short.contains("anneal --help") && !short.contains("--machine-jobs"));
    assert!(long.contains("--machine-jobs") && long.contains("[aliases: jobs, agents]"));
}

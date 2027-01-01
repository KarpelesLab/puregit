use super::*;

/// Emit completion definitions for the first argument. Later arguments
/// retain the shell's default filename completion.
pub(super) fn cmd_completion(args: &[String]) -> CmdResult {
    if args.len() > 1 {
        return Err(usage("completion", "[bash|zsh|fish]"));
    }
    let words = SUBCOMMANDS.join(" ");
    match args.first().map(String::as_str).unwrap_or("bash") {
        "bash" => println!(
            r#"_puregit_git() {{
  local cur="${{COMP_WORDS[COMP_CWORD]}}"
  if [ "$COMP_CWORD" -eq 1 ]; then
    COMPREPLY=( $(compgen -W "{words}" -- "$cur") )
  fi
}}
complete -o default -F _puregit_git puregit git"#
        ),
        "zsh" => println!(
            r#"#compdef puregit git
_puregit() {{
  _arguments '1:command:({words})' '*:file:_files'
}}
compdef _puregit puregit git"#
        ),
        "fish" => println!(
            "complete -c puregit -n 'not __fish_seen_subcommand_from {words}' -f -a '{words}'"
        ),
        name => {
            return Err(format!(
                "completion: unsupported shell '{name}' (try 'bash', 'zsh' or 'fish')"
            )
            .into());
        }
    }
    Ok(())
}

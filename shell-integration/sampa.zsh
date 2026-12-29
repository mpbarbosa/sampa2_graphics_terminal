# Sampa terminal — zsh shell integration (OSC 7 cwd + OSC 133 semantic prompt
# + a `help` command that prints the how-to-use guide).
#
# Enable it from your ~/.zshrc, either by evaluating the binary's copy:
#   eval "$(sampa2 --shell-integration zsh)"
# or by sourcing an installed / checked-out file:
#   [[ -r /usr/share/sampa/sampa.zsh ]] && source /usr/share/sampa/sampa.zsh
#   source /path/to/sampa/shell-integration/sampa.zsh
#
# It makes the command palette / man panel / preview features robust by giving the
# terminal exact prompt boundaries and the working directory. It is a no-op outside
# Sampa and safe to source unconditionally.

[[ "$TERM_PROGRAM" == "sampa-terminal" ]] || return 0
[[ -o interactive ]] || return 0

# OSC 7: report the cwd as a file:// URL.
__sampa_osc7() {
  printf '\e]7;file://%s%s\e\\' "${HOST}" "${PWD}"
}

# OSC 133 marks.
__sampa_precmd() {
  local ret=$?
  # D: previous command finished (with its exit code). A: a new prompt starts.
  printf '\e]133;D;%s\e\\' "$ret"
  __sampa_osc7
  printf '\e]133;A\e\\'
}
__sampa_preexec() {
  # C: the command is about to run; its output begins here.
  printf '\e]133;C\e\\'
}

autoload -Uz add-zsh-hook
add-zsh-hook precmd __sampa_precmd
add-zsh-hook preexec __sampa_preexec

# B: end of prompt / start of command input. Appended zero-width to the prompt.
PROMPT="${PROMPT}%{"$'\e]133;B\e\\'"%}"

# --- Tab completion of options for commands with no completion of their own ---------
# Tab on a word starting with `-`, for a command zsh has no completion for, offers the
# options its man page documents — with their descriptions — read by
# `sampa2 --complete-options`. A command that has a completion of its own keeps it, and
# when nothing is found zsh completes as it always would (files).
#   SAMPA_COMPLETE_OPTIONS=0  turn this off (set it before this file is sourced)
#   SAMPA_COMPLETE_HELP=1     with no man page, also read `<command> --help` (this RUNS the
#                             command: a timeout and a denylist of destructive ones apply)
# Idea from zsh-help-complete (https://github.com/tanaydin/zsh-help-complete, MIT).
if [[ "${SAMPA_COMPLETE_OPTIONS:-1}" != 0 ]]; then
  typeset -gA __sampa_opt_cache   # command -> its options, once per shell

  # Offer the current command's documented options; status 1 when it has none.
  __sampa_complete_options() {
    [[ $PREFIX == -* ]] || return 1
    local cmd=${words[1]}
    if (( ! ${+__sampa_opt_cache[$cmd]} )); then
      __sampa_opt_cache[$cmd]=$(command "${SAMPA2_BIN:-sampa2}" --complete-options "$cmd" 2>/dev/null)
    fi
    local -a plain valued
    local line name desc
    for line in "${(@f)__sampa_opt_cache[$cmd]}"; do
      [[ -n $line ]] || continue
      name=${line%%$'\t'*} desc=${line#*$'\t'}
      [[ -n $desc ]] && line="$name:$desc" || line=$name
      # `--width=` takes its value after the `=`: no space after it.
      if [[ $name == *= ]]; then valued+=("$line"); else plain+=("$line"); fi
    done
    (( $#plain + $#valued )) || return 1
    _describe -t options option plain -- valued -S ''
  }

  # The -default- completer: options first, else whatever -default- was before.
  __sampa_complete_default() {
    __sampa_complete_options && return 0
    "${__sampa_prev_default:-_default}" "$@"
  }

  # compdef exists only once compinit has run, which ~/.zshrc may do after sourcing this,
  # so register at the first prompt that has it.
  __sampa_register_completion() {
    (( ${+functions[compdef]} )) || return 0
    add-zsh-hook -d precmd __sampa_register_completion
    local prev=${_comps[-default-]}
    # Leave a -default- that something else installed alone.
    [[ -z $prev || $prev == _default ]] || return 0
    typeset -g __sampa_prev_default=${prev:-_default}
    compdef __sampa_complete_default -default-
  }
  add-zsh-hook precmd __sampa_register_completion
fi

# --- Folder badges -----------------------------------------------------------------
# Sampa puts a dot after the git and Claude Code folders `ls` lists. It learns each name's
# path from the links `ls --hyperlink` attaches, so add that to `ls`: on top of a plain `ls`
# alias of yours, never over a function, another program or a --hyperlink choice you made.
# `=auto` keeps pipes and redirections free of links.
#   SAMPA_FOLDER_BADGES=0  leave `ls` alone (set it before this file is sourced)
if [[ "${SAMPA_FOLDER_BADGES:-1}" != 0 ]]; then
  # At the first prompt, once ~/.zshrc has set its aliases.
  __sampa_link_ls() {
    add-zsh-hook -d precmd __sampa_link_ls
    (( ${+functions[ls]} )) && return 0
    local cur=${aliases[ls]:-ls}
    [[ $cur == ls || $cur == "ls "* ]] || return 0
    [[ $cur == *[\;\|\&\<\>\#]* || $cur == *--hyperlink* ]] && return 0
    command ls --hyperlink=auto -d / &>/dev/null || return 0   # BSD, busybox
    alias ls="$cur --hyperlink=auto"
  }
  add-zsh-hook precmd __sampa_link_ls
fi

# `help`: Sampa's how-to-use guide (shortcuts from your live config); `help credits`: the
# third-party software Sampa is built on. zsh has no `help` builtin, so any other
# `help <topic>` falls back to its man page. `function` form so an existing `help` alias
# can't break the definition. SAMPA2_BIN is exported by Sampa itself.
function help {
  if [[ $# -eq 1 && $1 == credits ]]; then
    "${SAMPA2_BIN:-sampa2}" help credits
  elif (( $# )); then
    man "$@"
  else
    "${SAMPA2_BIN:-sampa2}" help
  fi
}

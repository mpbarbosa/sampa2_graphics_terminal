# Sampa terminal — bash shell integration (OSC 7 cwd + OSC 133 semantic prompt
# + a `help` command that prints the how-to-use guide).
#
# Enable it from your ~/.bashrc, either by evaluating the binary's copy:
#   eval "$(sampa2 --shell-integration bash)"
# or by sourcing an installed / checked-out file:
#   [[ -r /usr/share/sampa/sampa.bash ]] && source /usr/share/sampa/sampa.bash
#
# No-op outside Sampa and safe to source unconditionally. Bash lacks zsh's precmd/
# preexec hooks, so this uses PROMPT_COMMAND (precmd) and a DEBUG trap (preexec);
# the DEBUG-trap `C` mark is best-effort.

[[ "$TERM_PROGRAM" == "sampa-terminal" ]] || return 0
case "$-" in *i*) ;; *) return 0 ;; esac  # interactive only

__sampa_osc7() {
  printf '\e]7;file://%s%s\e\\' "${HOSTNAME}" "${PWD}"
}

# precmd: D (previous exit) + cwd + A (prompt start). Runs via PROMPT_COMMAND.
__sampa_precmd() {
  local ret=$?
  printf '\e]133;D;%s\e\\' "$ret"
  __sampa_osc7
  printf '\e]133;A\e\\'
  __sampa_preexec_armed=1
  [[ -n $__sampa_completion_pending ]] && __sampa_register_completion
  [[ -n $__sampa_link_ls_pending ]] && __sampa_link_ls
  return 0
}

# preexec: C (output start). The DEBUG trap fires before every command; we gate it
# so it only fires once per prompt (for the user's command, not for PROMPT_COMMAND).
__sampa_preexec_armed=0
__sampa_debug() {
  [[ -n "$COMP_LINE" ]] && return                 # skip during completion
  [[ "$BASH_COMMAND" == "__sampa_precmd" ]] && return
  if [[ "$__sampa_preexec_armed" == 1 ]]; then
    __sampa_preexec_armed=0
    printf '\e]133;C\e\\'
  fi
}
trap '__sampa_debug' DEBUG

case "$PROMPT_COMMAND" in
  *__sampa_precmd*) ;;
  *) PROMPT_COMMAND="__sampa_precmd${PROMPT_COMMAND:+; $PROMPT_COMMAND}" ;;
esac

# B: end of prompt / start of command input.
PS1="${PS1}\[\e]133;B\e\\\\\]"

# --- Tab completion of options for commands with no completion of their own ---------
# Tab on a word starting with `-`, for a command bash has no completion for, offers the
# options its man page documents, read by `sampa2 --complete-options`. A command with a
# completion of its own keeps it (bash-completion's lazily loaded ones included), and
# when nothing is found bash completes as it always would (files).
#   SAMPA_COMPLETE_OPTIONS=0  turn this off (set it before this file is sourced)
#   SAMPA_COMPLETE_HELP=1     with no man page, also read `<command> --help` (this RUNS the
#                             command: a timeout and a denylist of destructive ones apply)
# Idea from zsh-help-complete (https://github.com/tanaydin/zsh-help-complete, MIT).
if [[ "${SAMPA_COMPLETE_OPTIONS:-1}" != 0 ]] && (( BASH_VERSINFO[0] >= 4 )); then
  declare -gA __sampa_opt_cache=()   # command -> its options, once per shell

  # Offer $1's documented options that match the current word; status 1 when none do.
  __sampa_complete_options() {
    local cmd=$1 cur=${COMP_WORDS[COMP_CWORD]} name _desc
    [[ $cur == -* ]] || return 1
    if [[ -z ${__sampa_opt_cache[$cmd]+set} ]]; then
      __sampa_opt_cache[$cmd]=$(command "${SAMPA2_BIN:-sampa2}" --complete-options "$cmd" 2>/dev/null)
    fi
    COMPREPLY=()
    while IFS=$'\t' read -r name _desc; do
      [[ -n $name && $name == "$cur"* ]] && COMPREPLY+=("$name")
    done <<< "${__sampa_opt_cache[$cmd]}"
    (( ${#COMPREPLY[@]} )) || return 1
    # `--width=` takes its value after the `=`: no space after it.
    [[ ${#COMPREPLY[@]} == 1 && ${COMPREPLY[0]} == *= ]] && compopt -o nospace
    return 0
  }

  # In front of bash-completion's generic fallback, for a command it found nothing for.
  __sampa_complete_minimal() {
    __sampa_complete_options "$1" && return 0
    if declare -F _comp_complete_minimal >/dev/null; then _comp_complete_minimal "$@"
    elif declare -F _minimal >/dev/null; then _minimal "$@"
    else compopt -o bashdefault -o default; COMPREPLY=()
    fi
  }

  # The default completion (-D): whatever it was before — bash-completion's loader — then
  # the options.
  __sampa_complete_default() {
    local cmd=$1 ret spec
    if [[ -n $__sampa_prev_default ]]; then
      "$__sampa_prev_default" "$@"; ret=$?
      if (( ret == 124 )); then
        # The loader set a completion for $cmd and asks bash to retry with it. If all it
        # found was its generic fallback, put the options in front of that.
        spec=$(complete -p -- "$cmd" 2>/dev/null)
        [[ $spec == *"_minimal "* ]] && complete -F __sampa_complete_minimal -- "$cmd"
        return 124
      fi
      (( ${#COMPREPLY[@]} )) && return "$ret"
    fi
    __sampa_complete_options "$cmd" && return 0
    compopt -o bashdefault -o default
    COMPREPLY=()
  }

  # At the first prompt, once ~/.bashrc (and any bash-completion it loads) has run.
  __sampa_register_completion() {
    unset __sampa_completion_pending
    local spec
    spec=$(complete -p -D 2>/dev/null)
    if [[ $spec == *" -F "* ]]; then
      __sampa_prev_default=${spec##* -F }
      __sampa_prev_default=${__sampa_prev_default%% *}
      [[ $__sampa_prev_default == __sampa_complete_default ]] && return 0
    fi
    complete -D -F __sampa_complete_default -o bashdefault -o default
  }
  __sampa_completion_pending=1
fi

# --- Folder badges -----------------------------------------------------------------
# Sampa puts a dot after the git and Claude Code folders `ls` lists. It learns each name's
# path from the links `ls --hyperlink` attaches, so add that to `ls`: on top of a plain `ls`
# alias of yours, never over a function, another program or a --hyperlink choice you made.
# `=auto` keeps pipes and redirections free of links.
#   SAMPA_FOLDER_BADGES=0  leave `ls` alone (set it before this file is sourced)
if [[ "${SAMPA_FOLDER_BADGES:-1}" != 0 ]]; then
  # At the first prompt, once ~/.bashrc has set its aliases.
  __sampa_link_ls() {
    unset __sampa_link_ls_pending
    declare -F ls >/dev/null && return 0
    local cur=${BASH_ALIASES[ls]:-ls}
    [[ $cur == ls || $cur == "ls "* ]] || return 0
    [[ $cur == *[\;\|\&\<\>\#]* || $cur == *--hyperlink* ]] && return 0
    command ls --hyperlink=auto -d / &>/dev/null || return 0   # BSD, busybox
    alias ls="$cur --hyperlink=auto"
  }
  __sampa_link_ls_pending=1
fi

# `help`: Sampa's how-to-use guide (shortcuts from your live config); `help credits`: the
# third-party software Sampa is built on (bash has no `credits` builtin). With other
# arguments it stays bash's own builtin, so `help cd` works as before. `function` form so
# an existing `help` alias can't break the definition. SAMPA2_BIN is exported by Sampa itself.
function help {
  if [[ $# -eq 1 && $1 == credits ]]; then
    "${SAMPA2_BIN:-sampa2}" help credits
  elif (( $# )); then
    builtin help "$@"
  else
    "${SAMPA2_BIN:-sampa2}" help
  fi
}

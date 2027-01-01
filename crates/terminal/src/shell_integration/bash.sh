# Loaded by Cheetah in place of ~/.bashrc, which it loads first.
# It marks where each prompt starts and reports how each command ended.

if [[ -n "${CHEETAH_SHELL_LOGIN:-}" ]]; then
    unset CHEETAH_SHELL_LOGIN
    [[ -r /etc/profile ]] && . /etc/profile
    if [[ -r ~/.bash_profile ]]; then
        . ~/.bash_profile
    elif [[ -r ~/.bash_login ]]; then
        . ~/.bash_login
    elif [[ -r ~/.profile ]]; then
        . ~/.profile
    fi
else
    [[ -r ~/.bashrc ]] && . ~/.bashrc
fi

__cheetah_prompt=0
__cheetah_command=
# Expanded when the prompt is drawn, so that the text in PS1 stays the same and can be found again.
__cheetah_open='\[\e]8;id=cheetah-$__cheetah_prompt;cheetah-prompt:$__cheetah_prompt\a\]'
__cheetah_close='\[\e]8;;\a\]'

__cheetah_report() {
    local status=$? number=$((__cheetah_prompt + 1))
    # Counts the commands, so that an empty line is not taken for one.
    if ((BASH_VERSINFO[0] > 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] >= 4))); then
        number='\#'
        number=${number@P}
    fi
    if [[ -n "$__cheetah_command" && "$number" != "$__cheetah_command" ]]; then
        builtin printf '\e]2;cheetah-exit:%s:%s\a' "$__cheetah_prompt" "$status"
    fi
    __cheetah_command=$number
    __cheetah_prompt=$((__cheetah_prompt + 1))
    return "$status"
}

__cheetah_mark() {
    PS1=${PS1//"$__cheetah_open"/}
    PS1=${PS1//"$__cheetah_close"/}
    PS1=$__cheetah_open$PS1$__cheetah_close
}

if [[ "$(declare -p PROMPT_COMMAND 2>/dev/null)" == "declare -a"* ]]; then
    PROMPT_COMMAND=(__cheetah_report "${PROMPT_COMMAND[@]}" __cheetah_mark)
else
    PROMPT_COMMAND=$'__cheetah_report\n'"${PROMPT_COMMAND:-}"$'\n__cheetah_mark'
    # The functions don't exist in the shells that this one starts.
    export -n PROMPT_COMMAND
fi

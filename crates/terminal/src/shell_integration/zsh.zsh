# Loaded by Cheetah as .zshenv. It gives back the real ZDOTDIR, so that zsh goes on with the files
# of the user, and then marks where each prompt starts and reports how each command ended.

if [[ -n "${CHEETAH_ZDOTDIR+set}" ]]; then
    export ZDOTDIR="$CHEETAH_ZDOTDIR"
    unset CHEETAH_ZDOTDIR
else
    unset ZDOTDIR
fi

{
    if [[ -r "${ZDOTDIR:-$HOME}/.zshenv" ]]; then
        source "${ZDOTDIR:-$HOME}/.zshenv"
    fi
} always {
    if [[ -o interactive ]]; then
        typeset -gi __cheetah_prompt=0
        typeset -g __cheetah_ran=

        __cheetah_preexec() {
            __cheetah_ran=1
        }

        __cheetah_precmd() {
            local exit_status=$?
            emulate -L zsh -o extendedglob
            if [[ -n "$__cheetah_ran" ]]; then
                builtin printf '\e]2;cheetah-exit:%s:%s\a' "$__cheetah_prompt" "$exit_status"
            fi
            __cheetah_ran=
            __cheetah_prompt=$((__cheetah_prompt + 1))

            PS1=${PS1//$'%{\e]8;id=cheetah-'[0-9]##$';cheetah-prompt:'[0-9]##$'\a%}'/}
            PS1=${PS1//$'%{\e]8;;\a%}'/}
            PS1=$'%{\e]8;id=cheetah-'$__cheetah_prompt$';cheetah-prompt:'$__cheetah_prompt$'\a%}'$PS1$'%{\e]8;;\a%}'
        }

        # Added when the first prompt is about to be drawn, to come after what .zshrc adds.
        __cheetah_start() {
            precmd_functions=(${precmd_functions:#__cheetah_start} __cheetah_precmd)
            preexec_functions+=(__cheetah_preexec)
            unfunction __cheetah_start
            __cheetah_precmd
        }
        typeset -ga precmd_functions preexec_functions
        precmd_functions+=(__cheetah_start)
    fi
}

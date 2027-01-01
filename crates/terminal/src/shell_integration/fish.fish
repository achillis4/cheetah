# Loaded by Cheetah through XDG_DATA_DIRS. It marks where each prompt starts and reports how each
# command ended.

if set -q CHEETAH_FISH_DATA_DIR
    # A list separated by colons, which fish only does by itself for names that end in PATH.
    set -gx --path XDG_DATA_DIRS "$XDG_DATA_DIRS"
    if set -l index (contains -i -- "$CHEETAH_FISH_DATA_DIR" $XDG_DATA_DIRS)
        set -e XDG_DATA_DIRS[$index]
    end
    if not count $XDG_DATA_DIRS >/dev/null
        set -e XDG_DATA_DIRS
    end
    set -e CHEETAH_FISH_DATA_DIR

    if status is-interactive
        set -g __cheetah_prompt 0

        function __cheetah_start --on-event fish_prompt
            functions -e __cheetah_start
            functions -q fish_prompt
            or return
            functions -c fish_prompt __cheetah_user_prompt

            function fish_prompt
                # First, because prompts show the status of the last command.
                set -l text (__cheetah_user_prompt | string collect)
                printf '\e]8;id=cheetah-%s;cheetah-prompt:%s\a' $__cheetah_prompt $__cheetah_prompt
                printf %s $text
                printf '\e]8;;\a'
            end

            function __cheetah_next --on-event fish_prompt
                set -g __cheetah_prompt (math $__cheetah_prompt + 1)
            end
            __cheetah_next
        end

        function __cheetah_report --on-event fish_postexec
            printf '\e]2;cheetah-exit:%s:%s\a' $__cheetah_prompt $status
        end
    end
end

# Claude Code runs this in the shell of every Bash command, before the command (bash or zsh).
# It moves the shell into a systemd scope of its own: under memory pressure systemd-oomd
# kills a whole unit, which would otherwise be the terminal with every session in it.
# Not inside a vramd job, whose limits must keep holding, and not in another PID namespace,
# where $$ names some other process. If anything is missing the command runs as before.
case $(cat /proc/$$/cgroup && readlink /proc/$$/ns/pid) in
*/vramd-* | */agent-cmd-*) ;;
*/user@*'pid:[4026531836]')
    if busctl --user call org.freedesktop.systemd1 /org/freedesktop/systemd1 \
        org.freedesktop.systemd1.Manager StartTransientUnit 'ssa(sv)a(sa(sv))' \
        "agent-cmd-$$.scope" fail 2 PIDs au 1 $$ CollectMode s inactive-or-failed 0 >/dev/null; then
        # The call only queues the move.
        for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
            case $(cat /proc/$$/cgroup) in */agent-cmd-*) break ;; esac
            sleep 0.01
        done
    fi
    ;;
esac 2>/dev/null

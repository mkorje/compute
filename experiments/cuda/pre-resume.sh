#!/bin/sh
# A CRIU action script. CRIU runs it after restoring credentials, while
# every restored task is still stopped. If any task holds a capability,
# which only a tampered image can arrange, kill them all before they run.
[ "$CRTOOLS_SCRIPT_ACTION" = pre-resume ] || exit 0
tasks='' privileged=''
walk() {
	tasks="$tasks $1"
	for task in /proc/"$1"/task/*; do
		while read -r key value; do
			case $key in
			CapInh: | CapPrm: | CapEff: | CapAmb:)
				case $value in *[!0]*) privileged=1 ;; esac
				;;
			esac
		done <"$task/status"
		children=''
		read -r children <"$task/children" || true
		for child in $children; do walk "$child"; done
	done
}
walk "$CRTOOLS_INIT_PID"
[ -z "$privileged" ] && exit 0
echo "pre-resume: a restored task holds capabilities; killing$tasks" >&2
kill -KILL $tasks
exit 1

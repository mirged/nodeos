# Debian's bash on NodeOS: fork, pipes and wait (make test-linux).
# Every check prints one line the test script expects.
echo "fork-test: subst=$(echo inner)"
echo "fork-test: pipe=$(printf 'b\na\n' | /usr/bin/sort | /usr/bin/tr '\n' ,)"
( exit 3 ); echo "fork-test: subshell status=$?"
/usr/bin/sleep 0 & wait $!; echo "fork-test: wait status=$?"
echo "fork-test: lines=$(/usr/bin/ls /home/linux | /usr/bin/wc -l)"
f() { echo "$1$1"; }; echo "fork-test: function=$(f ab | /usr/bin/tr a-z A-Z)"
echo "fork-test: done"

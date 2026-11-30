//! Linux: a process's start time from `/proc/<pid>/stat` (field 22, clock ticks since boot).

pub(super) fn started(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name (field 2) is parenthesized and may hold spaces or parentheses, so fields are
    // counted after its LAST ')': the next is field 3, so field 22 is the 20th after it.
    let after_name = &stat[stat.rfind(')')? + 1..];
    after_name.split_whitespace().nth(19)?.parse().ok()
}

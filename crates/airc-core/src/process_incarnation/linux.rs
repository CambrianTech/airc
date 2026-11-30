//! Linux: a process's start time from `/proc/<pid>/stat` (field 22, clock ticks since boot). A
//! missing file is no such process; any other failed read says nothing.

pub(super) fn started(pid: u32) -> Result<Option<u64>, String> {
    let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("/proc/{pid}/stat: {error}")),
    };
    // The command name (field 2) is parenthesized and may hold spaces or parentheses, so fields are
    // counted after its LAST ')': the next is field 3, so field 22 is the 20th after it.
    let after_name = stat
        .rfind(')')
        .map(|close| &stat[close + 1..])
        .ok_or_else(|| format!("/proc/{pid}/stat has no command name"))?;
    after_name
        .split_whitespace()
        .nth(19)
        .and_then(|field| field.parse().ok())
        .map(Some)
        .ok_or_else(|| format!("/proc/{pid}/stat has no start time"))
}

use std::{
    fs,
    io::{self, Write},
    path::Path,
};

/// Atomically replaces `target` with a private file (mode 0600 on Unix).
/// Sync the replacement in the same directory before renaming it so a failed
/// write never truncates the previous file.
pub(crate) fn atomic_write(target: &Path, content: &[u8]) -> io::Result<()> {
    write(target, content, false)
}

pub(crate) fn create_private(target: &Path, content: &[u8]) -> io::Result<()> {
    write(target, content, true)
}

fn write(target: &Path, content: &[u8], exclusive: bool) -> io::Result<()> {
    let temp = target.with_extension(format!("{:032x}.tmp", rand::random::<u128>()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }

    let mut file = options.open(&temp)?;
    let written = file.write_all(content).and_then(|()| file.sync_all());
    drop(file);

    let result = written.and_then(|()| {
        if exclusive {
            // Link only a complete private file. An existing target always wins.
            fs::hard_link(&temp, target)
        } else {
            fs::rename(&temp, target)
        }
    });
    if exclusive || result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

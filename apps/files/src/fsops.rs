//! Copying, moving and deleting files and folder trees.
use std::io;
use std::path::{Path, PathBuf};

/// Copy a file, link or folder tree to `dst` (which must not exist).
pub fn copy(src: &Path, dst: &Path) -> io::Result<()> {
    let md = std::fs::symlink_metadata(src)?;
    if md.file_type().is_symlink() {
        std::os::unix::fs::symlink(std::fs::read_link(src)?, dst)
    } else if md.is_dir() {
        std::fs::create_dir(dst)?;
        std::fs::set_permissions(dst, md.permissions())?;
        for e in std::fs::read_dir(src)? {
            let e = e?;
            copy(&e.path(), &dst.join(e.file_name()))?;
        }
        Ok(())
    } else {
        std::fs::copy(src, dst).map(|_| ())
    }
}

/// Move: a rename, or across filesystems a copy and then a delete.
pub fn move_to(src: &Path, dst: &Path) -> io::Result<()> {
    match std::fs::rename(src, dst) {
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            copy(src, dst)?;
            remove(src)
        }
        r => r,
    }
}

/// Delete a file, link or folder tree.
pub fn remove(p: &Path) -> io::Result<()> {
    let md = std::fs::symlink_metadata(p)?;
    if md.is_dir() { std::fs::remove_dir_all(p) } else { std::fs::remove_file(p) }
}

/// `dir/name`, or if that's taken `dir/name (copy)`, `dir/name (copy 2)`... keeping
/// the extension at the end.
pub fn free_name(dir: &Path, name: &str) -> PathBuf {
    let p = dir.join(name);
    if std::fs::symlink_metadata(&p).is_err() { return p; }
    let (stem, ext) = match name.rfind('.') { Some(i) if i > 0 => (&name[..i], &name[i..]), _ => (name, "") };
    for n in 1.. {
        let tag = if n == 1 { " (copy)".to_string() } else { format!(" (copy {})", n) };
        let p = dir.join(format!("{}{}{}", stem, tag, ext));
        if std::fs::symlink_metadata(&p).is_err() { return p; }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_move_remove() {
        let base = std::env::temp_dir().join(format!("files-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("a/sub")).unwrap();
        std::fs::write(base.join("a/sub/f.txt"), "hi").unwrap();
        std::os::unix::fs::symlink("sub/f.txt", base.join("a/link")).unwrap();
        assert_eq!(free_name(&base, "a"), base.join("a (copy)"));
        copy(&base.join("a"), &base.join("b")).unwrap();
        assert_eq!(std::fs::read_to_string(base.join("b/sub/f.txt")).unwrap(), "hi");
        assert_eq!(std::fs::read_link(base.join("b/link")).unwrap(), PathBuf::from("sub/f.txt"));
        std::fs::write(base.join("x.txt"), "").unwrap();
        assert_eq!(free_name(&base, "x.txt"), base.join("x (copy).txt"));
        std::fs::write(base.join("x (copy).txt"), "").unwrap();
        assert_eq!(free_name(&base, "x.txt"), base.join("x (copy 2).txt"));
        move_to(&base.join("b"), &base.join("c")).unwrap();
        assert!(!base.join("b").exists() && base.join("c/sub/f.txt").exists());
        remove(&base.join("c")).unwrap();
        remove(&base.join("a/link")).unwrap();
        assert!(base.join("a/sub/f.txt").exists(), "removing a link leaves its target");
        std::fs::remove_dir_all(&base).unwrap();
    }
}

//! SQLite's locks on the NAS share, the way its Windows code takes them.
//!
//! To write, SQLite turns its read lock into a write lock on the same bytes. A local disk
//! allows that; over SMB the write lock is refused by the read lock already there, so every
//! write fails with "database is locked". SQLite's Windows code gives the read lock up
//! first, which its other locks make safe. This does the same here, so a Windows PC and
//! this one keep each other out of the same database.

use std::ffi::{c_int, c_void};

use rusqlite::ffi;

/// The bytes SQLite's readers lock: `SHARED_FIRST` and `SHARED_SIZE` in its source.
const SHARED_FIRST: libc::off_t = 0x4000_0002;
const SHARED_SIZE: libc::off_t = 510;

/// Call before the first database is opened.
pub fn install() -> Result<(), String> {
    unsafe {
        let vfs = ffi::sqlite3_vfs_find(std::ptr::null());
        let set = vfs
            .as_ref()
            .and_then(|v| v.xSetSystemCall)
            .ok_or("SQLite's file layer can't be adjusted")?;
        let ours: unsafe extern "C" fn(c_int, c_int, *mut c_void) -> c_int = fcntl;
        let code = set(vfs, c"fcntl".as_ptr(), Some(std::mem::transmute(ours)));
        if code != ffi::SQLITE_OK {
            return Err(format!("SQLite refused the NAS locks: {code}"));
        }
    }
    Ok(())
}

unsafe extern "C" fn fcntl(fd: c_int, command: c_int, argument: *mut c_void) -> c_int {
    unsafe {
        if command != libc::F_SETLK {
            return libc::fcntl(fd, command, argument);
        }
        let wanted = &*argument.cast::<libc::flock>();
        let kind = c_int::from(wanted.l_type);
        if (wanted.l_start, wanted.l_len) != (SHARED_FIRST, SHARED_SIZE) || kind == libc::F_UNLCK {
            return libc::fcntl(fd, command, argument);
        }
        let again = |kind: c_int| {
            let mut lock = *wanted;
            lock.l_type = kind as _;
            libc::fcntl(fd, libc::F_SETLK, &raw mut lock)
        };
        again(libc::F_UNLCK);
        let result = libc::fcntl(fd, command, argument);
        if result != 0 && kind == libc::F_WRLCK {
            let refused = *libc::__errno_location();
            again(libc::F_RDLCK);
            *libc::__errno_location() = refused;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn databases_still_read_write_and_exclude_each_other() {
        install().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let open = || {
            let c = rusqlite::Connection::open(&path).unwrap();
            c.busy_timeout(std::time::Duration::ZERO).unwrap();
            c
        };
        let (a, b) = (open(), open());
        a.execute_batch("create table t(n); begin immediate; insert into t values(1);")
            .unwrap();
        assert!(b.execute("insert into t values(2)", []).is_err());
        a.execute_batch("commit").unwrap();
        b.execute("insert into t values(2)", []).unwrap();
        let n: i64 = a
            .query_row("select count(*) from t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2);
    }
}

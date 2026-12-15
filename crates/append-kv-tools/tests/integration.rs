// SPDX-FileCopyrightText: 2026 xfnw
//
// SPDX-License-Identifier: EUPL-1.2

use std::{
    fs::File,
    io::{Read, Seek, Write},
    process::{Command, Stdio},
};
use tempfile::{NamedTempFile, TempDir};

static BIN: &str = env!("CARGO_BIN_EXE_akv");

macro_rules! assert_cmd {
    ($bin:expr, ($($arg:expr),* $(,)?), $stdout:expr, $stderr:expr, $status:expr) => {
        let cmd = Command::new($bin)
            $( .arg($arg) )*
            .output()
            .unwrap();
        assert_eq!(str::from_utf8(&cmd.stderr).unwrap(), $stderr);
        assert_eq!(str::from_utf8(&cmd.stdout).unwrap(), $stdout);
        assert_eq!(cmd.status.code().unwrap(), $status);
    }
}

#[test]
#[cfg_attr(miri, ignore)]
fn get_list_add() {
    let db = NamedTempFile::new().unwrap();
    assert_cmd!(
        BIN,
        (db.path(), "get", "meow"),
        "",
        "Error: Custom { kind: NotFound, error: \"key not found\" }\n",
        1
    );

    assert_cmd!(BIN, (db.path(), "list"), "", "", 0);

    let mut add = NamedTempFile::new().unwrap();
    write!(add, "awoo").unwrap();
    add.flush().unwrap();
    assert_cmd!(BIN, (db.path(), "add", "meow", add.path()), "", "", 0);

    assert_cmd!(BIN, (db.path(), "list"), "meow\n", "", 0);

    assert_cmd!(BIN, (db.path(), "get", "meow"), "awoo", "", 0);

    add.rewind().unwrap();
    add.as_file().set_len(0).unwrap();
    write!(add, "mow").unwrap();
    add.flush().unwrap();
    assert_cmd!(BIN, (db.path(), "add", "meow", add.path()), "", "", 0);

    assert_cmd!(BIN, (db.path(), "list"), "meow\n", "", 0);

    assert_cmd!(BIN, (db.path(), "get", "meow"), "mow", "", 0);
}

#[test]
#[cfg_attr(miri, ignore)]
fn stdin() {
    let db = NamedTempFile::new().unwrap();

    let mut cmd = Command::new(BIN)
        .arg(db.path())
        .arg("add")
        .arg("piss")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = cmd.stdin.take().unwrap();
    std::thread::spawn(move || stdin.write_all(b"net is foss").unwrap());

    let out = cmd.wait_with_output().unwrap();
    assert_eq!(str::from_utf8(&out.stderr).unwrap(), "");
    assert_eq!(str::from_utf8(&out.stdout).unwrap(), "");
    assert_eq!(out.status.code().unwrap(), 0);

    assert_cmd!(BIN, (db.path(), "get", "piss"), "net is foss", "", 0);
}

#[test]
#[cfg_attr(miri, ignore)]
fn vacuum() {
    let tmp = TempDir::new().unwrap();

    let pdb = tmp.path().join("pdb");
    let mut pdb_file = File::create_new(&pdb).unwrap();

    let ad = tmp.path().join("add");
    let mut add = File::create_new(&ad).unwrap();
    write!(add, "aaaa").unwrap();
    add.flush().unwrap();
    assert_cmd!(BIN, (&pdb, "add", "fox", &ad), "", "", 0);
    add.rewind().unwrap();
    write!(add, "meow").unwrap();
    add.flush().unwrap();
    assert_cmd!(BIN, (&pdb, "add", "wist", &ad), "", "", 0);

    assert_cmd!(BIN, (&pdb, "list"), "fox\nwist\n", "", 0);

    let db = tmp.path().join("db");
    File::create_new(&db).unwrap();

    add.rewind().unwrap();
    write!(add, "woem").unwrap();
    add.flush().unwrap();
    assert_cmd!(BIN, (&db, "add", "wist", &ad), "", "", 0);

    add.rewind().unwrap();
    write!(add, "aaaa").unwrap();
    add.flush().unwrap();
    assert_cmd!(BIN, (&db, "add", "fox", &ad), "", "", 0);

    add.rewind().unwrap();
    write!(add, "oh no").unwrap();
    add.flush().unwrap();
    assert_cmd!(BIN, (&db, "add", "deleteme", &ad), "", "", 0);

    add.rewind().unwrap();
    add.set_len(0).unwrap();
    write!(add, "meow").unwrap();
    add.flush().unwrap();
    assert_cmd!(BIN, (&db, "add", "wist", &ad), "", "", 0);

    assert_cmd!(BIN, (&db, "list"), "deleteme\nfox\nwist\n", "", 0);

    let fdb = tmp.path().join("fdb");
    assert_cmd!(BIN, (&db, "vacuum", "--include", "fox", &fdb), "", "", 0);
    assert_cmd!(BIN, (&fdb, "list"), "fox\n", "", 0);

    let ndb = tmp.path().join("ndb");
    assert_cmd!(BIN, (&db, "vacuum", "--exclude", "del", &ndb), "", "", 0);

    let mut ndb_file = File::open(&ndb).unwrap();
    let mut pdb_buf = vec![];
    let mut ndb_buf = vec![];
    pdb_file.read_to_end(&mut pdb_buf).unwrap();
    ndb_file.read_to_end(&mut ndb_buf).unwrap();
    assert_eq!(pdb_buf, ndb_buf);
}

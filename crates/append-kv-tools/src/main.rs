// SPDX-FileCopyrightText: 2026 xfnw
//
// SPDX-License-Identifier: EUPL-1.2

use append_kv::AppendKV;
use argh::{FromArgs, from_env};
use percent_encoding::{CONTROLS, percent_decode_str, percent_encode};
use regex::bytes::RegexSet;
use std::{borrow::Cow, error::Error, path::PathBuf};
use tokio::{
    fs::File,
    io::{AsyncBufReadExt, AsyncSeekExt, AsyncWriteExt, BufReader, BufWriter, copy, stdin, stdout},
};

/// tools for append-kv
#[derive(Debug, FromArgs)]
#[argh(help_triggers("-h", "--help"))]
struct Opt {
    #[argh(positional)]
    database_file: PathBuf,
    #[argh(subcommand)]
    command: Cmds,
}

#[derive(Debug, FromArgs)]
#[argh(subcommand)]
enum Cmds {
    List(ListArgs),
    Get(GetArgs),
    Add(AddArgs),
    Vacuum(VacuumArgs),
}

/// list percent-encoded keys
#[derive(Debug, FromArgs)]
#[argh(subcommand, name = "list")]
#[argh(help_triggers("-h", "--help"))]
struct ListArgs {}

/// get value corresponding to key
#[derive(Debug, FromArgs)]
#[argh(subcommand, name = "get")]
#[argh(help_triggers("-h", "--help"))]
struct GetArgs {
    /// percent-encoded key
    #[argh(positional)]
    key: String,
}

/// add a record
#[derive(Debug, FromArgs)]
#[argh(subcommand, name = "add")]
#[argh(help_triggers("-h", "--help"))]
struct AddArgs {
    /// percent-encoded key
    #[argh(positional)]
    key: String,
    /// file to read value from, or stdin if unspecified
    #[argh(positional)]
    value_file: Option<PathBuf>,
}

/// clean up shadowed records
#[derive(Debug, FromArgs)]
#[argh(subcommand, name = "vacuum")]
#[argh(help_triggers("-h", "--help"))]
struct VacuumArgs {
    /// skip records with key matching regex pattern
    #[argh(option, arg_name = "pattern")]
    exclude: Vec<String>,
    #[argh(positional)]
    destination_file: PathBuf,
}

async fn list(db: AppendKV) -> Result<(), Box<dyn Error>> {
    let mut stdout = stdout();

    let keys: Vec<_> = db.inner().keys().collect();
    for key in keys {
        for s in percent_encode(&key, CONTROLS) {
            stdout.write_all(s.as_bytes()).await?;
        }
        stdout.write_u8(b'\n').await?;
    }

    Ok(())
}

async fn get(db_file: File, db: AppendKV, args: GetArgs) -> Result<(), Box<dyn Error>> {
    let mut db_file = BufReader::new(db_file);
    let key: Cow<[u8]> = percent_decode_str(&args.key).into();
    let mut len = db.get(&mut db_file, &key).await?;
    let mut stdout = stdout();

    while len > 0 {
        db_file.fill_buf().await?;
        let buf = db_file.buffer();
        #[expect(clippy::cast_possible_truncation)]
        let consume = std::cmp::min(buf.len() as u64, len) as usize;

        stdout.write_all(&buf[..consume]).await?;

        db_file.consume(consume);
        len -= consume as u64;
    }

    Ok(())
}

async fn add(mut db_file: File, db: AppendKV, args: AddArgs) -> Result<(), Box<dyn Error>> {
    let mut source = if let Some(name) = args.value_file {
        File::open(name).await?
    } else {
        let mut tmp = File::from_std(tokio::task::spawn_blocking(tempfile::tempfile).await??);
        copy(&mut stdin(), &mut tmp).await?;
        tmp
    };

    let len = source.seek(std::io::SeekFrom::End(0)).await?;
    source.rewind().await?;
    let mut source = BufReader::new(source);

    let key: Cow<[u8]> = percent_decode_str(&args.key).into();
    db.insert_consistent(&mut db_file, &key, len, async move |f| {
        let mut len = len;

        while len > 0 {
            source.fill_buf().await?;
            let buf = source.buffer();
            #[expect(clippy::cast_possible_truncation)]
            let consume = std::cmp::min(buf.len() as u64, len) as usize;

            f.write_all(&buf[..consume]).await?;

            source.consume(consume);
            len -= consume as u64;
        }

        Ok::<(), Box<dyn Error>>(())
    })
    .await??;

    Ok(())
}

async fn vacuum(db_file: File, db: AppendKV, args: VacuumArgs) -> Result<(), Box<dyn Error>> {
    let exclude = RegexSet::new(args.exclude)?;

    let mut new_file = BufWriter::new(File::create_new(args.destination_file).await?);
    let new_db = AppendKV::open(&mut new_file).await?;
    let mut db_file = BufReader::new(db_file);
    let keys: Vec<_> = db.inner().keys().collect();

    for key in keys {
        if exclude.is_match(&key) {
            continue;
        }

        let mut len = db.get(&mut db_file, &key).await?;
        new_db.insert(&mut new_file, &key, len).await?;

        while len > 0 {
            db_file.fill_buf().await?;
            let buf = db_file.buffer();
            #[expect(clippy::cast_possible_truncation)]
            let consume = std::cmp::min(buf.len() as u64, len) as usize;

            new_file.write_all(&buf[..consume]).await?;

            db_file.consume(consume);
            len -= consume as u64;
        }
    }

    new_file.flush().await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let opt: Opt = from_env();

    let mut db_file = File::options()
        .read(true)
        .write(true)
        .truncate(false)
        .open(&opt.database_file)
        .await?;
    let db = AppendKV::open(&mut db_file).await?;

    match opt.command {
        Cmds::List(_) => list(db).await,
        Cmds::Get(args) => get(db_file, db, args).await,
        Cmds::Add(args) => add(db_file, db, args).await,
        Cmds::Vacuum(args) => vacuum(db_file, db, args).await,
    }?;

    Ok(())
}

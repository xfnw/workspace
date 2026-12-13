// SPDX-FileCopyrightText: 2026 xfnw
//
// SPDX-License-Identifier: MIT

//! append-only key-value database thing that will eat your data
//!
//! this is not very robust and has a rather foot-gun-full api,
//! but it is simple and avoids write amplification

#![expect(clippy::missing_panics_doc)]
#![expect(clippy::missing_errors_doc)]
#![expect(clippy::cast_possible_truncation)]

use patricia_tree::PatriciaMap;
use pin_project_lite::pin_project;
use std::{
    cmp::min,
    io::{self, SeekFrom},
    pin::Pin,
    sync::RwLock,
    task::{Context, Poll, ready},
};
use tokio::{
    fs::File,
    io::{
        AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncSeek, AsyncSeekExt,
        AsyncWrite, AsyncWriteExt, BufWriter, ReadBuf,
    },
    sync::{Mutex, MutexGuard},
};

pub trait AsyncSetLen {
    fn set_len(&mut self, size: u64) -> impl Future<Output = io::Result<()>>;
}

impl AsyncSetLen for File {
    fn set_len(&mut self, size: u64) -> impl Future<Output = io::Result<()>> {
        Self::set_len(self, size)
    }
}

impl<T> AsyncSetLen for BufWriter<T>
where
    T: AsyncWrite + AsyncSetLen + Unpin,
{
    async fn set_len(&mut self, size: u64) -> io::Result<()> {
        self.flush().await?;
        self.get_mut().set_len(size).await
    }
}

#[derive(Debug)]
pub struct AppendKV {
    offsets: RwLock<PatriciaMap<u64>>,
    next_offset: Mutex<u64>,
}

impl AppendKV {
    pub async fn open<F>(file: &mut F) -> io::Result<Self>
    where
        F: AsyncRead + AsyncSeek + Unpin,
    {
        let end = file.seek(SeekFrom::End(0)).await?;
        let mut offsets = PatriciaMap::new();
        let mut next_offset = 0;

        while next_offset < end {
            assert_eq!(file.seek(SeekFrom::Start(next_offset)).await?, next_offset);

            let key_len = file.read_u64().await?;
            next_offset += 8 + key_len;

            if next_offset > end {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "absurd key length",
                ));
            }

            let mut key = vec![0; key_len as usize];
            file.read_exact(&mut key).await?;

            offsets.insert(key, next_offset);

            let value_len = file.read_u64().await?;
            next_offset += 8 + value_len;
        }

        Ok(Self {
            offsets: RwLock::new(offsets),
            next_offset: Mutex::new(next_offset),
        })
    }

    pub fn contains_key(&self, key: impl AsRef<[u8]>) -> bool {
        self.offsets.read().unwrap().contains_key(key.as_ref())
    }

    pub fn inner(&self) -> std::sync::RwLockReadGuard<'_, PatriciaMap<u64>> {
        self.offsets.read().unwrap()
    }

    pub async fn get_pos<F, K>(&self, file: &mut F, key: K) -> io::Result<(u64, u64)>
    where
        F: AsyncRead + AsyncSeek + Unpin,
        K: AsRef<[u8]>,
    {
        let Some(offset) = self.offsets.read().unwrap().get(key).copied() else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "key not found"));
        };

        assert_eq!(file.seek(SeekFrom::Start(offset)).await?, offset);
        let length = file.read_u64().await?;

        Ok((offset + 8, length))
    }

    pub async fn get<F, K>(&self, file: &mut F, key: K) -> io::Result<u64>
    where
        F: AsyncRead + AsyncSeek + Unpin,
        K: AsRef<[u8]>,
    {
        Ok(self.get_pos(file, key).await?.1)
    }

    pub async fn get_reader<'a, F, K>(
        &self,
        file: &'a mut F,
        key: K,
    ) -> io::Result<EntryReader<&'a mut F>>
    where
        F: AsyncRead + AsyncSeek + Unpin,
        K: AsRef<[u8]>,
    {
        let (initial_offset, length) = self.get_pos(file, key).await?;
        Ok(EntryReader {
            inner: file,
            initial_offset,
            length,
        })
    }

    pub async fn get_vec<F, K>(&self, file: &mut F, key: K) -> io::Result<Vec<u8>>
    where
        F: AsyncRead + AsyncSeek + Unpin,
        K: AsRef<[u8]>,
    {
        let size = self.get(file, key).await?;
        let mut out = vec![0; size as usize];
        file.read_exact(&mut out).await?;
        Ok(out)
    }

    async fn insert_at<F>(
        &self,
        file: &mut F,
        key: &[u8],
        size: u64,
        next_offset: &mut MutexGuard<'_, u64>,
    ) -> Result<u64, io::Error>
    where
        F: AsyncWrite + AsyncSeek + AsyncSetLen + Unpin,
    {
        let data_offset = **next_offset + key.len() as u64 + 8;
        let new_len = data_offset + size + 8;
        file.set_len(new_len).await?;
        assert_eq!(
            file.seek(SeekFrom::Start(**next_offset)).await?,
            **next_offset
        );

        file.write_u64(key.len() as u64).await?;
        file.write_all(key).await?;
        file.write_u64(size).await?;

        **next_offset = new_len;
        Ok(data_offset)
    }

    pub async fn insert<F, K>(&self, file: &mut F, key: K, size: u64) -> io::Result<()>
    where
        F: AsyncWrite + AsyncSeek + AsyncSetLen + Unpin,
        K: AsRef<[u8]>,
    {
        let data_offset = {
            let mut next_offset = self.next_offset.lock().await;
            let data_offset = self
                .insert_at(file, key.as_ref(), size, &mut next_offset)
                .await?;
            file.flush().await?;
            data_offset
        };

        self.offsets.write().unwrap().insert(key, data_offset);

        Ok(())
    }

    pub async fn insert_consistent<F, K, C, O>(
        &self,
        file: &mut F,
        key: K,
        size: u64,
        callback: C,
    ) -> io::Result<O>
    where
        F: AsyncWrite + AsyncSeek + AsyncSetLen + Unpin,
        K: AsRef<[u8]>,
        C: AsyncFnOnce(&mut F) -> O,
    {
        let data_offset = self
            .insert_at(file, key.as_ref(), size, &mut self.next_offset.lock().await)
            .await?;

        let out = callback(file).await;

        file.flush().await?;

        self.offsets.write().unwrap().insert(key, data_offset);

        Ok(out)
    }

    pub async fn insert_slice<F, K>(&self, file: &mut F, key: K, value: &[u8]) -> io::Result<()>
    where
        F: AsyncWrite + AsyncSeek + AsyncSetLen + Unpin,
        K: AsRef<[u8]>,
    {
        self.insert_consistent(file, key, value.len() as u64, async |f| {
            f.write_all(value).await
        })
        .await?
    }

    pub async fn insert_from<F, K, R>(
        &self,
        file: &mut F,
        key: K,
        value: &mut R,
        size: u64,
    ) -> io::Result<()>
    where
        F: AsyncWrite + AsyncSeek + AsyncSetLen + Unpin,
        K: AsRef<[u8]>,
        R: AsyncBufRead + Unpin,
    {
        self.insert_consistent(file, key, size, async |f| copy_exact(value, f, size).await)
            .await?
    }

    pub async fn try_insert<F, K>(&self, file: &mut F, key: K, size: u64) -> io::Result<()>
    where
        F: AsyncWrite + AsyncSeek + AsyncSetLen + Unpin,
        K: AsRef<[u8]>,
    {
        let mut next_offset = self.next_offset.lock().await;

        // not leaving self.offsets locked here is fine since
        // the next_offset lock already prevents new inserts
        if self.contains_key(&key) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "key already exists",
            ));
        }

        let data_offset = self
            .insert_at(file, key.as_ref(), size, &mut next_offset)
            .await?;

        file.flush().await?;

        self.offsets.write().unwrap().insert(key, data_offset);

        Ok(())
    }

    pub async fn try_insert_slice<F, K>(&self, file: &mut F, key: K, value: &[u8]) -> io::Result<()>
    where
        F: AsyncWrite + AsyncSeek + AsyncSetLen + Unpin,
        K: AsRef<[u8]>,
    {
        self.try_insert(file, key, value.len() as u64).await?;
        file.write_all(value).await?;
        file.flush().await?;
        Ok(())
    }
}

pin_project! {
    #[must_use = "you should read from this"]
    pub struct EntryReader<R> {
        #[pin]
        inner: R,
        initial_offset: u64,
        length: u64,
    }
}

impl<R> EntryReader<R> {
    #[must_use]
    pub fn initial_offset(&self) -> u64 {
        self.initial_offset
    }
    #[must_use]
    pub fn remaining_length(&self) -> u64 {
        self.length
    }
}

impl<R> AsyncRead for EntryReader<R>
where
    R: AsyncRead,
{
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let mut project = self.project();
        // grumble grumble, pull_read takes specifically a ReadBuf
        // instead of anything that implements BufMut, so we cannot
        // just use BufMut::limit
        let amount_initialized = buf.initialized().len() - buf.filled().len();
        let amount_initialized = min(amount_initialized as u64, *project.length) as usize;
        // SAFETY: this is fed back into a ReadBuf,
        // which should uphold the same invariants
        let outer = unsafe { buf.unfilled_mut() };
        let clamped = min(outer.len() as u64, *project.length) as usize;
        let mut sliced_buf = ReadBuf::uninit(&mut outer[..clamped]);
        // SAFETY: this is less than or equal to how much the provided
        // buf said was already initialized
        unsafe { sliced_buf.assume_init(amount_initialized) };

        if let Err(e) = ready!(project.inner.as_mut().poll_read(cx, &mut sliced_buf)) {
            return Poll::Ready(Err(e));
        }

        // not doing this when the inner reader is not Ready should be fine,
        // no data should be getting written to the buffer when Pending
        let new_initialized = sliced_buf.initialized().len();
        let new_filled = sliced_buf.filled().len();

        if new_filled == 0 && !outer.is_empty() && *project.length != 0 {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "early eof",
            )));
        }

        // SAFETY: this is how much sliced_buf says was already initialized
        unsafe { buf.assume_init(new_initialized) };
        buf.advance(new_filled);
        *project.length -= new_filled as u64;

        Poll::Ready(Ok(()))
    }
}

impl<R> AsyncBufRead for EntryReader<R>
where
    R: AsyncBufRead,
{
    fn poll_fill_buf(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<&[u8]>> {
        let project = self.project();

        let buf = match ready!(project.inner.poll_fill_buf(cx)) {
            Ok(b) => b,
            Err(e) => return Poll::Ready(Err(e)),
        };

        if buf.is_empty() && *project.length != 0 {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "early eof",
            )));
        }

        let clamped = min(buf.len() as u64, *project.length) as usize;

        Poll::Ready(Ok(&buf[..clamped]))
    }

    fn consume(self: Pin<&mut Self>, amt: usize) {
        let project = self.project();
        let to_consume = min(amt as u64, *project.length) as usize;
        project.inner.consume(to_consume);
        *project.length -= to_consume as u64;
    }
}

async fn copy_exact<R, W>(src: &mut R, dest: &mut W, mut len: u64) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    while len > 0 {
        let buf = src.fill_buf().await?;
        if buf.is_empty() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "early eof"));
        }

        let consume = min(buf.len() as u64, len) as usize;

        dest.write_all(&buf[..consume]).await?;

        src.consume(consume);
        len -= consume as u64;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::{AppendKV, EntryReader, copy_exact};
    use std::{io, task::Poll};
    use tempfile::{NamedTempFile, tempfile};
    use tokio::{
        fs::File,
        io::{
            AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWriteExt,
            BufReader, BufWriter,
        },
    };

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn round_trip() {
        let file = tempfile().unwrap();
        let mut file = File::from_std(file);

        let kv = AppendKV::open(&mut file).await.unwrap();
        kv.try_insert_slice(&mut file, b"meow", b"woof")
            .await
            .unwrap();
        assert_eq!(
            kv.try_insert_slice(&mut file, b"meow", b"yip")
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );

        let mut buffered = BufWriter::new(file);
        kv.insert_slice(&mut buffered, b"wisteria noise", b"woem")
            .await
            .unwrap();
        kv.insert_from(&mut buffered, b"wisteria noise", &mut b"meow".as_slice(), 4)
            .await
            .unwrap();
        kv.insert(&mut buffered, b"empty", 6).await.unwrap();
        buffered.flush().await.unwrap();

        let mut file = buffered.into_inner();
        assert_eq!(kv.get_vec(&mut file, b"meow").await.unwrap(), b"woof");

        let kv = AppendKV::open(&mut file).await.unwrap();
        assert_eq!(
            kv.get_vec(&mut file, b"wisteria noise").await.unwrap(),
            b"meow"
        );
        assert_eq!(kv.get_vec(&mut file, b"meow").await.unwrap(), b"woof");
        assert_eq!(kv.get_vec(&mut file, b"empty").await.unwrap(), [0; 6]);
        assert_eq!(
            kv.get_vec(&mut file, b"mow").await.unwrap_err().kind(),
            io::ErrorKind::NotFound
        );

        assert_eq!(
            kv.inner().keys().collect::<Vec<_>>(),
            [
                b"empty".as_ref(),
                b"meow".as_ref(),
                b"wisteria noise".as_ref()
            ]
        );
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn partial_concurrency() {
        let temp = NamedTempFile::new().unwrap();

        {
            let mut file1 = File::from_std(temp.reopen().unwrap());
            let kv = AppendKV::open(&mut file1).await.unwrap();
            kv.insert(&mut file1, b"one", 4).await.unwrap();
            let mut file2 = BufWriter::new(File::from_std(temp.reopen().unwrap()));
            kv.insert(&mut file2, b"two", 9).await.unwrap();
            let mut file3 = File::from_std(temp.reopen().unwrap());
            kv.insert(&mut file3, b"three", 6).await.unwrap();

            file3.write_all(b"squeak").await.unwrap();
            file2.write_all(b"boops you").await.unwrap();
            file1.write_all(b"meow").await.unwrap();

            file3.flush().await.unwrap();
            file1.flush().await.unwrap();
            file2.flush().await.unwrap();
        }

        let mut file = File::from_std(temp.into_file());
        let kv = AppendKV::open(&mut file).await.unwrap();
        assert_eq!(kv.get_vec(&mut file, b"one").await.unwrap(), b"meow");
        assert_eq!(kv.get_vec(&mut file, b"two").await.unwrap(), b"boops you");
        assert_eq!(kv.get_vec(&mut file, b"three").await.unwrap(), b"squeak");
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn position() {
        let file = tempfile().unwrap();
        let mut file = File::from_std(file);
        let kv = AppendKV::open(&mut file).await.unwrap();

        kv.insert_slice(&mut file, "yip", b"yap").await.unwrap();
        kv.insert_slice(&mut file, "meow", b"woof").await.unwrap();

        assert_eq!(
            kv.get_pos(&mut file, "yip").await.unwrap().0,
            file.stream_position().await.unwrap()
        );
        assert_eq!(
            kv.get_pos(&mut file, "meow").await.unwrap().0,
            file.stream_position().await.unwrap()
        );
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn key_length() {
        let file = tempfile().unwrap();
        let mut file = File::from_std(file);

        file.write_all(&[0u8; 16]).await.unwrap();

        AppendKV::open(&mut file).await.unwrap();

        file.rewind().await.unwrap();
        file.write_all(&8u64.to_be_bytes()).await.unwrap();

        assert_eq!(
            AppendKV::open(&mut file).await.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );

        file.rewind().await.unwrap();
        file.write_all(&9u64.to_be_bytes()).await.unwrap();

        assert_eq!(
            AppendKV::open(&mut file).await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn get_reader() {
        let file = tempfile().unwrap();
        let mut file = File::from_std(file);
        let kv = AppendKV::open(&mut file).await.unwrap();

        kv.insert_from(&mut file, "meow", &mut b"wisteria is a cat".as_slice(), 17)
            .await
            .unwrap();

        let mut reader = kv.get_reader(&mut file, "meow").await.unwrap();
        assert_eq!(reader.initial_offset(), 20);
        assert_eq!(reader.remaining_length(), 17);
        let mut out = vec![];
        tokio::io::copy(&mut reader, &mut out).await.unwrap();
        assert_eq!(&out, b"wisteria is a cat");
    }

    #[tokio::test]
    async fn reader() {
        let data = b"cold wet cats";

        let mut reader = EntryReader {
            inner: &mut data.as_slice(),
            initial_offset: 0,
            length: 4,
        };
        let mut out = vec![];
        tokio::io::copy(&mut reader, &mut out).await.unwrap();
        assert_eq!(&out, b"cold");

        let mut reader = EntryReader {
            inner: &mut data.as_slice(),
            initial_offset: 0,
            length: 13,
        };
        let mut out = [0u8; 0];
        reader.read_exact(&mut out).await.unwrap();
        let mut out = vec![];
        tokio::io::copy(&mut reader, &mut out).await.unwrap();
        assert_eq!(&out, b"cold wet cats");

        let mut reader = EntryReader {
            inner: &mut data.as_slice(),
            initial_offset: 0,
            length: 14,
        };
        let mut out = vec![];
        assert_eq!(
            tokio::io::copy(&mut reader, &mut out)
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );

        let mut reader = EntryReader {
            inner: &mut data.as_slice(),
            initial_offset: 0,
            length: 20,
        };
        let mut out = [0u8; 4];
        reader.read_exact(&mut out).await.unwrap();
        assert_eq!(&out, b"cold");
        reader.read_exact(&mut out).await.unwrap();
        assert_eq!(&out, b" wet");
        reader.read_exact(&mut out).await.unwrap();
        assert_eq!(&out, b" cat");
        assert_eq!(
            reader.read_exact(&mut out).await.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[tokio::test]
    async fn reader_buffered() {
        let data = b"cold wet cats";

        let mut reader = EntryReader {
            inner: &mut BufReader::new(data.as_slice()),
            initial_offset: 0,
            length: 4,
        };
        assert_eq!(reader.fill_buf().await.unwrap(), b"cold");
        reader.consume(3);
        assert_eq!(reader.fill_buf().await.unwrap(), b"d");
        reader.consume(1);
        assert_eq!(reader.fill_buf().await.unwrap(), b"");

        let mut reader = EntryReader {
            inner: &mut BufReader::new(data.as_slice()),
            initial_offset: 0,
            length: 13,
        };
        assert_eq!(reader.fill_buf().await.unwrap(), b"cold wet cats");
        reader.consume(13);
        assert_eq!(reader.fill_buf().await.unwrap(), b"");

        let mut reader = EntryReader {
            inner: &mut BufReader::new(data.as_slice()),
            initial_offset: 0,
            length: 14,
        };
        assert_eq!(reader.fill_buf().await.unwrap(), b"cold wet cats");
        reader.consume(13);
        assert_eq!(
            reader.fill_buf().await.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );

        let mut reader = EntryReader {
            inner: &mut BufReader::with_capacity(4, data.as_slice()),
            initial_offset: 0,
            length: 20,
        };
        assert_eq!(reader.fill_buf().await.unwrap(), b"cold");
        reader.consume(4);
        assert_eq!(reader.fill_buf().await.unwrap(), b" wet");
        reader.consume(4);
        assert_eq!(reader.fill_buf().await.unwrap(), b" cat");
        reader.consume(4);
        assert_eq!(reader.fill_buf().await.unwrap(), b"s");
        reader.consume(1);
        assert_eq!(
            reader.fill_buf().await.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[tokio::test]
    async fn reader_inner_err() {
        static VORE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();

        struct FakeReader;

        impl AsyncRead for FakeReader {
            fn poll_read(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                _buf: &mut tokio::io::ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                Poll::Ready(Err(io::Error::from(io::ErrorKind::BrokenPipe)))
            }
        }

        impl AsyncBufRead for FakeReader {
            fn poll_fill_buf(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> Poll<io::Result<&[u8]>> {
                Poll::Ready(Err(io::Error::from(io::ErrorKind::Unsupported)))
            }

            fn consume(self: std::pin::Pin<&mut Self>, amt: usize) {
                VORE.set(amt).unwrap();
            }
        }

        let mut reader = EntryReader {
            inner: FakeReader,
            initial_offset: 0,
            length: 69,
        };

        let mut out = vec![];
        assert_eq!(
            tokio::io::copy(&mut reader, &mut out)
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::BrokenPipe
        );

        assert_eq!(
            reader.fill_buf().await.unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );

        assert_eq!(VORE.get(), None);
        reader.consume(4);
        assert_eq!(*VORE.get().unwrap(), 4);
    }

    #[tokio::test]
    async fn copy() {
        let mut inp = b"meow meow im a cow".as_slice();
        let mut out = vec![];
        copy_exact(&mut inp, &mut out, 4).await.unwrap();
        assert_eq!(out, b"meow");
        assert_eq!(inp, b" meow im a cow");

        let mut inp = b"awoo".as_slice();
        let mut out = vec![];
        assert_eq!(
            copy_exact(&mut inp, &mut out, 5).await.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert_eq!(out, b"awoo");
        assert_eq!(inp, b"");
    }
}

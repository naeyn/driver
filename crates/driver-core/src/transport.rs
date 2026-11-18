//! Local socket plumbing: named pipe on Windows, unix socket elsewhere, via
//! `interprocess`. Messages are newline-delimited JSON.

use std::io;

use interprocess::local_socket::tokio::prelude::*;
use interprocess::local_socket::tokio::{Listener, Stream};
use interprocess::local_socket::{GenericFilePath, GenericNamespaced, ListenerOptions, Name};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines, ReadHalf, WriteHalf};

/// Resolve a socket name. Names with a path separator are socket files; everything
/// else is a namespaced name (`\\.\pipe\<name>` on Windows, abstract on Linux,
/// `/tmp/<name>` on other unixes).
pub fn socket_name(name: &str) -> io::Result<Name<'static>> {
    if name.contains('/') || (cfg!(unix) && name.ends_with(".sock")) {
        name.to_string().to_fs_name::<GenericFilePath>()
    } else if cfg!(windows) && name.starts_with(r"\\.\pipe\") {
        name[r"\\.\pipe\".len()..]
            .to_string()
            .to_ns_name::<GenericNamespaced>()
    } else {
        name.to_string().to_ns_name::<GenericNamespaced>()
    }
}

/// Connect to a core.
pub async fn connect(name: &str) -> io::Result<Stream> {
    Stream::connect(socket_name(name)?).await
}

/// Listen on `name`. Fails with `AddrInUse` if another listener owns it.
pub fn listen(name: &str) -> io::Result<Listener> {
    let opts = ListenerOptions::new().name(socket_name(name)?);
    #[cfg(unix)]
    let opts = opts.try_overwrite(true);
    opts.create_tokio()
}

/// Split a stream into a line reader and a line writer.
pub fn split(stream: Stream) -> (Lines<BufReader<ReadHalf<Stream>>>, LineWriter) {
    let (r, w) = tokio::io::split(stream);
    (BufReader::new(r).lines(), LineWriter { inner: w })
}

/// Writes one message per line.
pub struct LineWriter {
    inner: WriteHalf<Stream>,
}

impl LineWriter {
    pub async fn send(&mut self, line: &str) -> io::Result<()> {
        let mut buf = Vec::with_capacity(line.len() + 1);
        buf.extend_from_slice(line.as_bytes());
        buf.push(b'\n');
        self.inner.write_all(&buf).await?;
        self.inner.flush().await
    }
}

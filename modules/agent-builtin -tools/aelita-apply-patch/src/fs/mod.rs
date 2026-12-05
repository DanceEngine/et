mod no_follow;
mod regular_file;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_path_uri::PathUri;
use std::fs::Metadata;
use std::future::Future;
use std::io::{self, ErrorKind, Read};
use std::pin::Pin;
use std::sync::{Arc, LazyLock};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::fs as tokio_fs;
use tokio::task;
use tokio_util::sync::CancellationToken;

const FILE_READ_CHUNK_SIZE: usize = 1024 * 1024;
const MAX_READ_FILE_BYTES: u64 = 512 * 1024 * 1024;

pub type FileSystemResult<T> = io::Result<T>;
pub type FileSystemFuture<'a, T> = Pin<Box<dyn Future<Output = FileSystemResult<T>> + Send + 'a>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReadFileOptions {
    pub follow_symlinks: bool,
}

impl Default for ReadFileOptions {
    fn default() -> Self {
        Self {
            follow_symlinks: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WriteFileOptions {
    pub follow_symlinks: bool,
}

impl Default for WriteFileOptions {
    fn default() -> Self {
        Self {
            follow_symlinks: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GetMetadataOptions {
    pub follow_symlinks: bool,
}

impl Default for GetMetadataOptions {
    fn default() -> Self {
        Self {
            follow_symlinks: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CreateDirectoryOptions {
    pub recursive: bool,
    pub follow_symlinks: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RemoveOptions {
    pub recursive: bool,
    pub force: bool,
    pub follow_symlinks: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileMetadata {
    pub is_directory: bool,
    pub is_file: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub created_at_ms: i64,
    pub modified_at_ms: i64,
}

/// Abstract filesystem interface consumed by patch verification and application.
pub trait PatchFileSystem: Send + Sync {
    fn read_file<'a>(
        &'a self,
        path: &'a PathUri,
        options: ReadFileOptions,
    ) -> FileSystemFuture<'a, Vec<u8>>;

    fn read_file_text<'a>(
        &'a self,
        path: &'a PathUri,
        options: ReadFileOptions,
    ) -> FileSystemFuture<'a, String> {
        Box::pin(async move {
            let bytes = self.read_file(path, options).await?;
            String::from_utf8(bytes).map_err(|err| io::Error::new(ErrorKind::InvalidData, err))
        })
    }

    fn write_file<'a>(
        &'a self,
        path: &'a PathUri,
        contents: Vec<u8>,
        options: WriteFileOptions,
    ) -> FileSystemFuture<'a, ()>;

    fn create_directory<'a>(
        &'a self,
        path: &'a PathUri,
        options: CreateDirectoryOptions,
    ) -> FileSystemFuture<'a, ()>;

    fn get_metadata<'a>(
        &'a self,
        path: &'a PathUri,
        options: GetMetadataOptions,
    ) -> FileSystemFuture<'a, FileMetadata>;

    fn remove<'a>(
        &'a self,
        path: &'a PathUri,
        options: RemoveOptions,
    ) -> FileSystemFuture<'a, ()>;
}

/// Default local filesystem implementation supporting both symlink-following and
/// strict no-follow operations.
#[derive(Clone, Copy, Debug, Default)]
pub struct LocalFileSystem;

pub static LOCAL_FS: LazyLock<Arc<dyn PatchFileSystem>> =
    LazyLock::new(|| Arc::new(LocalFileSystem));

impl LocalFileSystem {
    async fn read_file_impl(
        &self,
        path: &PathUri,
        options: ReadFileOptions,
    ) -> FileSystemResult<Vec<u8>> {
        let path = path.to_abs_path()?;
        read_local_file(path, options).await
    }

    async fn write_file_impl(
        &self,
        path: &PathUri,
        contents: Vec<u8>,
        options: WriteFileOptions,
    ) -> FileSystemResult<()> {
        let path = path.to_abs_path()?;
        if options.follow_symlinks {
            tokio_fs::write(path.as_path(), contents).await
        } else {
            no_follow::write_file(path.as_path(), contents).await
        }
    }

    async fn create_directory_impl(
        &self,
        path: &PathUri,
        options: CreateDirectoryOptions,
    ) -> FileSystemResult<()> {
        let path = path.to_abs_path()?;
        if !options.follow_symlinks {
            return no_follow::create_directory(path.as_path(), options.recursive).await;
        }
        if options.recursive {
            tokio_fs::create_dir_all(path.as_path()).await
        } else {
            tokio_fs::create_dir(path.as_path()).await
        }
    }

    async fn get_metadata_impl(
        &self,
        path: &PathUri,
        options: GetMetadataOptions,
    ) -> FileSystemResult<FileMetadata> {
        let path = path.to_abs_path()?;
        if !options.follow_symlinks {
            return no_follow::metadata(path.as_path()).await;
        }
        let symlink_metadata = tokio_fs::symlink_metadata(path.as_path()).await?;
        let is_symlink = symlink_metadata.is_symlink();
        let metadata = if is_symlink {
            tokio_fs::metadata(path.as_path()).await?
        } else {
            symlink_metadata
        };
        Ok(file_metadata(&metadata, is_symlink))
    }

    async fn remove_impl(&self, path: &PathUri, options: RemoveOptions) -> FileSystemResult<()> {
        let path = path.to_abs_path()?;
        if !options.follow_symlinks {
            return no_follow::remove(path.as_path(), options.recursive, options.force).await;
        }
        match tokio_fs::symlink_metadata(path.as_path()).await {
            Ok(metadata) => {
                let file_type = metadata.file_type();
                if file_type.is_dir() {
                    if options.recursive {
                        tokio_fs::remove_dir_all(path.as_path()).await?;
                    } else {
                        tokio_fs::remove_dir(path.as_path()).await?;
                    }
                } else {
                    tokio_fs::remove_file(path.as_path()).await?;
                }
                Ok(())
            }
            Err(err) if err.kind() == ErrorKind::NotFound && options.force => Ok(()),
            Err(err) => Err(err),
        }
    }
}

impl PatchFileSystem for LocalFileSystem {
    fn read_file<'a>(
        &'a self,
        path: &'a PathUri,
        options: ReadFileOptions,
    ) -> FileSystemFuture<'a, Vec<u8>> {
        Box::pin(self.read_file_impl(path, options))
    }

    fn write_file<'a>(
        &'a self,
        path: &'a PathUri,
        contents: Vec<u8>,
        options: WriteFileOptions,
    ) -> FileSystemFuture<'a, ()> {
        Box::pin(self.write_file_impl(path, contents, options))
    }

    fn create_directory<'a>(
        &'a self,
        path: &'a PathUri,
        options: CreateDirectoryOptions,
    ) -> FileSystemFuture<'a, ()> {
        Box::pin(self.create_directory_impl(path, options))
    }

    fn get_metadata<'a>(
        &'a self,
        path: &'a PathUri,
        options: GetMetadataOptions,
    ) -> FileSystemFuture<'a, FileMetadata> {
        Box::pin(self.get_metadata_impl(path, options))
    }

    fn remove<'a>(
        &'a self,
        path: &'a PathUri,
        options: RemoveOptions,
    ) -> FileSystemFuture<'a, ()> {
        Box::pin(self.remove_impl(path, options))
    }
}

async fn read_local_file(
    path: AbsolutePathBuf,
    options: ReadFileOptions,
) -> io::Result<Vec<u8>> {
    let cancelled = CancellationToken::new();
    let _cancel_on_drop = cancelled.clone().drop_guard();
    task::spawn_blocking(move || {
        if cancelled.is_cancelled() {
            return Err(io::Error::other("file read cancelled"));
        }
        let file = if options.follow_symlinks {
            regular_file::open_read_sync(path.as_path())?
        } else {
            no_follow::open_file(path.as_path())?
        };
        let metadata = file.metadata()?;
        if metadata.len() > MAX_READ_FILE_BYTES {
            return Err(file_too_large_error());
        }
        let capacity = usize::try_from(metadata.len()).unwrap_or(0);
        let mut bytes = Vec::with_capacity(capacity);
        CancellableReader {
            reader: file.take(MAX_READ_FILE_BYTES + 1),
            cancelled,
        }
        .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_READ_FILE_BYTES {
            return Err(file_too_large_error());
        }
        Ok(bytes)
    })
    .await
    .map_err(|error| io::Error::other(format!("filesystem task failed: {error}")))?
}

struct CancellableReader<R> {
    reader: R,
    cancelled: CancellationToken,
}

impl<R: Read> Read for CancellableReader<R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if self.cancelled.is_cancelled() {
            return Err(io::Error::other("file read cancelled"));
        }
        let count = bytes.len().min(FILE_READ_CHUNK_SIZE);
        self.reader.read(&mut bytes[..count])
    }
}

fn file_too_large_error() -> io::Error {
    io::Error::new(
        ErrorKind::InvalidInput,
        format!("file is too large to read: limit is {MAX_READ_FILE_BYTES} bytes"),
    )
}

pub(crate) fn file_metadata(metadata: &Metadata, is_symlink: bool) -> FileMetadata {
    FileMetadata {
        is_directory: metadata.is_dir(),
        is_file: metadata.is_file(),
        is_symlink,
        size: metadata.len(),
        created_at_ms: metadata_time_ms(metadata.created()),
        modified_at_ms: metadata_time_ms(metadata.modified()),
    }
}

fn metadata_time_ms(time: io::Result<SystemTime>) -> i64 {
    match time {
        Ok(timestamp) => system_time_to_unix_ms(timestamp),
        Err(_err) => 0,
    }
}

pub(crate) fn system_time_to_unix_ms(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_millis()).unwrap_or(0),
        Err(_err) => 0,
    }
}

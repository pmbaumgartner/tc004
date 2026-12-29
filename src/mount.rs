//! Shows the camera's photos as a read-only disc in Finder.
//!
//! macOS can open a disk image from a web address. We serve one from this computer
//! and make it up as macOS reads it: folders come from the camera's file list, and
//! a photo is fetched when something opens it. This needs no extra software, and
//! Finder treats the result like any other drive.

use crate::blocker::Permission;
use crate::camera::{self, Camera};
use crate::command::run;
use crate::disc::{self, Disc, File};
use crate::session::Session;
use anyhow::{Context, Result, bail};
use nusb::DeviceId;
use std::collections::VecDeque;
use std::io;
use std::net::Ipv4Addr;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tokio::time::sleep;

const LABEL: &str = "TC004 Mini";
const IMAGE: &str = "tc004-mini.iso";
/// macOS reads a photo in small pieces, so keep the latest ones in memory, up to
/// this many bytes. That is about 900 photos.
const KEEP: usize = 64 << 20;
/// The most to send at once.
const CHUNK: u64 = 1 << 20;

/// Show the camera in Finder once, and explain how to finish.
pub async fn once(permission: Permission) -> Result<()> {
    let mut session = Session::mount()?;
    let camera = Camera::open(permission).await?;
    let count = camera.items.len();
    let mut stop = Stop::new()?;
    let end = mount(&mut session, camera, &mut stop, |folder| {
        println!("Finder now shows {count} photo(s) on the drive \"{LABEL}\".");
        println!("Location: {}", folder.display());
        println!("Keep this running. To finish, eject the drive or press Ctrl-C.");
    });
    match end.await? {
        End::Ejected(_) | End::Stopped => println!("Ejected. You can unplug the camera."),
        End::Import => println!("Ejected for import."),
        End::Unplugged(_) => println!("The camera was unplugged or turned off."),
    }
    Ok(())
}

/// Requests to quit: Ctrl-C, closing the terminal, or logging out.
pub struct Stop([Signal; 3]);

impl Stop {
    pub fn new() -> io::Result<Self> {
        Ok(Self([
            signal(SignalKind::interrupt())?,
            signal(SignalKind::hangup())?,
            signal(SignalKind::terminate())?,
        ]))
    }

    pub async fn requested(&mut self) {
        let [interrupt, hangup, terminate] = &mut self.0;
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = hangup.recv() => {}
            _ = terminate.recv() => {}
        }
    }
}

/// Why the drive went away and which connection the watcher should skip.
pub enum End {
    Ejected(Option<DeviceId>),
    Unplugged(DeviceId),
    Stopped,
    Import,
}

/// Show the camera in Finder until something ends it. Calls `ready` with its folder.
pub async fn mount(
    session: &mut Session,
    camera: Camera,
    stop: &mut Stop,
    ready: impl FnOnce(&Path),
) -> Result<End> {
    if camera.unreadable > 0 {
        eprintln!(
            "Warning: the camera could not describe {} item(s).",
            camera.unreadable
        );
    }
    // Opening the camera can reset USB, so take the connection ID after retries.
    let connection = camera::connection();
    let source = Arc::new(Source::new(camera).await?);
    let result = async {
        clean_up(session).await?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        // Other accounts on this Mac can reach the server too, so make the path a secret.
        let path = format!("/{}/{IMAGE}", secret()?);
        let url = format!("http://{}{path}", listener.local_addr()?);
        session.record(&url)?;
        serve(listener, path, &source, async {
            let result = show(session, &url, connection, stop, ready).await;
            clean_up(session).await?;
            result
        })
        .await
    }
    .await;

    let camera = Arc::into_inner(source)
        .context("the image server is still running")?
        .photos
        .into_inner()
        .camera;
    if let Err(error) = camera.close().await
        && !matches!(result, Ok(End::Unplugged(_)))
    {
        eprintln!("Warning: the camera did not disconnect cleanly: {error}");
    }
    result
}

/// Keep both locks until the camera is closed, including on errors.
pub async fn for_import() -> Result<Session> {
    let mut session = Session::import().await?;
    clean_up(&mut session).await?;
    Ok(session)
}

async fn show(
    session: &Session,
    url: &str,
    connection: Option<DeviceId>,
    stop: &mut Stop,
    ready: impl FnOnce(&Path),
) -> Result<End> {
    let mut stop = pin!(stop.requested());

    let folder = tokio::select! {
        folder = attach(url) => folder?,
        () = &mut stop => return Ok(End::Stopped),
    };
    ready(&folder);
    tokio::select! {
        end = wait(session, &folder, connection) => end,
        () = &mut stop => Ok(End::Stopped),
    }
}

/// Wait until the drive or camera is gone, or the importer needs the camera.
async fn wait(session: &Session, folder: &Path, connection: Option<DeviceId>) -> Result<End> {
    loop {
        sleep(Duration::from_secs(1)).await;
        if !is_mounted(folder).await {
            return Ok(End::Ejected(connection));
        }
        if let Some(id) = connection
            && camera::connection() != Some(id)
        {
            return Ok(End::Unplugged(id));
        }
        if session.import_requested()? {
            return Ok(End::Import);
        }
    }
}

/// A mounted folder is on another device than the folder that holds it.
async fn is_mounted(folder: &Path) -> bool {
    let Some(parent) = folder.parent() else {
        return false;
    };
    match (
        tokio::fs::metadata(folder).await,
        tokio::fs::metadata(parent).await,
    ) {
        (Ok(folder), Ok(parent)) => folder.dev() != parent.dev(),
        _ => false,
    }
}

/// Ask macOS to open the disk image. Returns the folder where it appears.
async fn attach(url: &str) -> Result<PathBuf> {
    let new = run(
        "/usr/sbin/diskutil",
        &["image", "attach", "--readOnly", url],
    )
    .await;
    let output = match new {
        Ok(output) => output,
        // Older versions of macOS have only this command.
        Err(error) => run("/usr/bin/hdiutil", &["attach", "-readonly", url])
            .await
            .map_err(|older| anyhow::anyhow!("{error:#}; {older:#}"))
            .context("macOS could not open the drive")?,
    };
    mount_point(&output).context("macOS opened the drive but did not say where")
}

/// Find the folder in output such as `/dev/disk4 <tab> <tab> /Volumes/TC004 Mini`.
fn mount_point(output: &str) -> Option<PathBuf> {
    output
        .lines()
        .filter(|line| line.starts_with("/dev/"))
        .filter_map(|line| line.rsplit('\t').next())
        .find(|last| last.starts_with('/') && !last.starts_with("/dev/"))
        .map(PathBuf::from)
}

/// Only the camera lock holder may detach the exact URL it recorded, including
/// after a crash. Recheck before forcing an eject in case the disk number changed.
async fn clean_up(session: &mut Session) -> Result<()> {
    let url = session.previous()?;
    if url.is_empty() {
        return Ok(());
    }
    if !valid_image_url(&url) {
        session.record("")?;
        bail!(
            "cleared an incomplete camera session record. Eject any remaining camera drive in Finder and try again"
        );
    }
    let find = async || {
        let info = run("/usr/bin/hdiutil", &["info"]).await?;
        device(&info, &url)
    };
    if let Some(disk) = find().await? {
        if run("/usr/sbin/diskutil", &["eject", &disk]).await.is_err()
            && find().await?.as_ref() == Some(&disk)
        {
            run("/usr/bin/hdiutil", &["detach", "-force", &disk]).await?;
        }
        if find().await?.is_some() {
            bail!("could not eject the drive \"{LABEL}\". Eject it in Finder");
        }
    }
    session.record("")
}

fn valid_image_url(url: &str) -> bool {
    let Some((port, rest)) = url
        .strip_prefix("http://127.0.0.1:")
        .and_then(|s| s.split_once('/'))
    else {
        return false;
    };
    let Some((token, name)) = rest.split_once('/') else {
        return false;
    };
    port.parse::<u16>().is_ok_and(|n| n != 0)
        && token.len() == 32
        && token.bytes().all(|c| c.is_ascii_hexdigit())
        && name == IMAGE
}

/// Find the whole disk in one matching section of hdiutil info.
fn device(info: &str, url: &str) -> Result<Option<String>> {
    let mut found = None;
    let mut wanted = false;
    for line in info.lines() {
        if line.starts_with("====")
            || line
                .split_once(':')
                .is_some_and(|(key, _)| key.trim() == "image-path")
        {
            if wanted {
                bail!("macOS did not identify the camera disk");
            }
            wanted = line
                .split_once(':')
                .is_some_and(|(_, value)| value.trim() == url);
        } else if wanted && line.starts_with("/dev/") {
            let disk = line.split_whitespace().next().unwrap_or_default();
            if found.is_some()
                || !disk
                    .strip_prefix("/dev/disk")
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            {
                bail!("could not uniquely identify the camera disk");
            }
            found = Some(disk.to_owned());
            wanted = false;
        }
    }
    if wanted {
        bail!("macOS did not identify the camera disk");
    }
    Ok(found)
}

fn secret() -> io::Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes)?;
    Ok(format!("{:032x}", u128::from_ne_bytes(bytes)))
}

/// The disc, and the camera that its photos come from.
struct Source {
    disc: Disc,
    photos: Mutex<Photos>,
}

struct Photos {
    camera: Camera,
    /// Photos fetched lately, newest last.
    recent: VecDeque<(usize, Arc<[u8]>)>,
}

impl Source {
    async fn new(camera: Camera) -> Result<Self> {
        let now = SystemTime::now();
        let files: Vec<File> = camera
            .items
            .iter()
            .map(|item| File {
                path: item
                    .path
                    .iter()
                    .map(|name| name.to_string_lossy().into_owned())
                    .collect(),
                size: item.size,
                modified: disc::date(item.modified().unwrap_or(now)),
            })
            .collect();
        let disc = match Disc::new(LABEL, &files, disc::date(now)) {
            Ok(disc) => disc,
            Err(error) => {
                let _ = camera.close().await;
                return Err(error.into());
            }
        };
        Ok(Self {
            disc,
            photos: Mutex::new(Photos {
                camera,
                recent: VecDeque::new(),
            }),
        })
    }

    async fn append(&self, reply: &mut Vec<u8>, start: u64, length: usize) -> Result<()> {
        let files = self.disc.files_in(start, length);
        let mut contents = Vec::with_capacity(files.len());
        for index in files {
            // The camera can do only one thing at a time, so take turns.
            let photo = self.photos.lock().await.get(index).await?;
            contents.push((index, photo));
        }
        self.disc.append(reply, start, length, &contents);
        Ok(())
    }
}

impl Photos {
    async fn get(&mut self, index: usize) -> Result<Arc<[u8]>> {
        if let Some((_, photo)) = self.recent.iter().find(|(i, _)| *i == index) {
            return Ok(photo.clone());
        }
        let camera = &self.camera;
        let item = &camera.items[index];
        let photo = camera
            .download(item)
            .await
            .with_context(|| format!("could not read {}", item.path.display()))?;
        let photo: Arc<[u8]> = photo.into();
        self.recent.push_back((index, photo.clone()));
        let mut size: usize = self.recent.iter().map(|(_, p)| p.len()).sum();
        while size > KEEP
            && let Some((_, oldest)) = self.recent.pop_front()
        {
            size -= oldest.len();
        }
        Ok(photo)
    }
}

/// Keep the server alive through detach, then close even idle HTTP connections.
async fn serve<T>(
    listener: TcpListener,
    path: String,
    source: &Arc<Source>,
    operation: impl Future<Output = T>,
) -> T {
    let path: Arc<str> = path.into();
    let mut clients = JoinSet::new();
    let mut operation = pin!(operation);
    let result = loop {
        tokio::select! {
            result = &mut operation => break result,
            _ = clients.join_next(), if !clients.is_empty() => {}
            incoming = listener.accept() => match incoming {
                Ok((stream, _)) => {
                    let (path, source) = (path.clone(), source.clone());
                    clients.spawn(async move {
                        // macOS reconnects if a connection breaks.
                        let _ = answer(stream, &path, &source).await;
                    });
                }
                Err(_) => sleep(Duration::from_millis(100)).await,
            }
        }
    };
    drop(listener);
    // Wait for the current USB download. Interrupting one confuses the camera.
    let _idle = source.photos.lock().await;
    clients.shutdown().await;
    result
}

/// Answer requests on one connection until the other side closes it.
async fn answer(mut stream: TcpStream, path: &str, source: &Source) -> io::Result<()> {
    let size = source.disc.size();
    let mut received = Vec::new();
    while let Some(head) = next_request(&mut stream, &mut received).await? {
        let request = match Request::parse(&head) {
            Some(request) if request.path == path => request,
            _ => return refuse(&mut stream, "404 Not Found").await,
        };
        let (start, end) = match request.range {
            Some((start, end)) => (start, end.map_or(size, |e| e.saturating_add(1).min(size))),
            None => (0, size),
        };
        if start >= end {
            return refuse(&mut stream, "416 Range Not Satisfiable").await;
        }

        let status = match request.range {
            Some(_) => format!(
                "206 Partial Content\r\nContent-Range: bytes {start}-{}/{size}",
                end - 1
            ),
            None => "200 OK".to_owned(),
        };
        let mut reply = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\n\
             Content-Type: application/octet-stream\r\n\r\n",
            end - start
        )
        .into_bytes();
        if !request.wants_body {
            stream.write_all(&reply).await?;
            continue;
        }
        let mut at = start;
        while at < end {
            let length = (end - at).min(CHUNK);
            if let Err(error) = source.append(&mut reply, at, length as usize).await {
                eprintln!("Warning: {error:#}");
                if at == start {
                    return refuse(&mut stream, "500 Internal Server Error").await;
                }
                // Too late to say so, but closing early shows that it failed.
                return Ok(());
            }
            stream.write_all(&reply).await?;
            reply.clear();
            at += length;
        }
    }
    Ok(())
}

async fn refuse(stream: &mut TcpStream, status: &str) -> io::Result<()> {
    let reply = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    stream.write_all(reply.as_bytes()).await
}

/// Receive up to the blank line that ends a request. `None` means there are no more.
async fn next_request(
    stream: &mut TcpStream,
    received: &mut Vec<u8>,
) -> io::Result<Option<String>> {
    const END: &[u8] = b"\r\n\r\n";
    loop {
        if let Some(at) = received.windows(END.len()).position(|w| w == END) {
            let head = received.drain(..at + END.len()).collect::<Vec<_>>();
            return Ok(Some(String::from_utf8_lossy(&head).into_owned()));
        }
        if received.len() > 16 << 10 || stream.read_buf(received).await? == 0 {
            return Ok(None);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Request<'a> {
    path: &'a str,
    wants_body: bool,
    /// First byte, and last byte if given.
    range: Option<(u64, Option<u64>)>,
}

impl<'a> Request<'a> {
    fn parse(head: &'a str) -> Option<Self> {
        let mut lines = head.lines();
        let mut first = lines.next()?.split(' ');
        let wants_body = match first.next()? {
            "GET" => true,
            "HEAD" => false,
            _ => return None,
        };
        let path = first.next()?;
        let range = lines
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("range"))
            .and_then(|(_, value)| value.trim().strip_prefix("bytes=")?.split_once('-'))
            .and_then(|(start, end)| {
                let end = match end {
                    "" => None,
                    end => Some(end.parse().ok()?),
                };
                Some((start.parse().ok()?, end))
            });
        Some(Self {
            path,
            wants_body,
            range,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera::tests::simulated;

    #[tokio::test]
    async fn serves_the_disc_over_http() {
        let folder = tempfile::tempdir().unwrap();
        // Cross a response chunk boundary and leave padding after the photo.
        let photo: Vec<u8> = (0..CHUNK + 70_000).map(|i| (i % 251) as u8).collect();
        std::fs::create_dir(folder.path().join("IR202612")).unwrap();
        std::fs::write(folder.path().join("IR202612/a.jpeg"), &photo).unwrap();

        let source = Arc::new(Source::new(simulated(folder.path()).await).await.unwrap());
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut idle = serve(listener, "/secret/x.iso".into(), &source, async {
            let ask = async |request: &str| {
                let mut stream = TcpStream::connect(address).await.unwrap();
                stream.write_all(request.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
                let mut reply = Vec::new();
                stream.read_to_end(&mut reply).await.unwrap();
                let at = reply.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
                let body = reply.split_off(at + 4);
                (String::from_utf8(reply).unwrap(), body)
            };

            let (head, body) = ask("HEAD /secret/x.iso HTTP/1.1\r\n\r\n").await;
            let size = source.disc.size();
            assert!(head.starts_with("HTTP/1.1 200 OK\r\n"));
            assert!(head.contains(&format!("Content-Length: {size}\r\n")));
            assert!(body.is_empty());

            let (_, whole) = ask("GET /secret/x.iso HTTP/1.1\r\n\r\n").await;
            assert_eq!(whole.len() as u64, size);
            let end = 131_072 + photo.len();
            assert!(whole[131_072..end] == photo);
            assert!(whole[end..].iter().all(|&byte| byte == 0));

            let range = "GET /secret/x.iso HTTP/1.1\r\nRange: bytes=131069-\r\n\r\n";
            let (_, body) = ask(range).await;
            assert!(body == whole[131_069..]);

            // Two requests on one connection, as macOS does.
            let one = "GET /secret/x.iso HTTP/1.1\r\nrange: bytes=131072-131081\r\n\r\n";
            let (head, body) = ask(&one.repeat(2)).await;
            assert!(head.starts_with("HTTP/1.1 206 "));
            assert!(head.contains(&format!("Content-Range: bytes 131072-131081/{size}\r\n")));
            assert_eq!(body[..10], whole[131_072..131_082]);
            assert!(body[10..].starts_with(b"HTTP/1.1 206 "));

            let (head, _) = ask("GET /guess/x.iso HTTP/1.1\r\n\r\n").await;
            assert!(head.starts_with("HTTP/1.1 404 "));
            let far = format!("GET /secret/x.iso HTTP/1.1\r\nRange: bytes={size}-\r\n\r\n");
            assert!(ask(&far).await.0.starts_with("HTTP/1.1 416 "));
            let mut idle = TcpStream::connect(address).await.unwrap();
            idle.write_all(b"HEAD /secret/x.iso HTTP/1.1\r\n\r\n")
                .await
                .unwrap();
            next_request(&mut idle, &mut Vec::new())
                .await
                .unwrap()
                .unwrap();
            idle
        })
        .await;
        assert_eq!(idle.read(&mut [0]).await.unwrap(), 0);
        assert!(TcpStream::connect(address).await.is_err());
        assert_eq!(Arc::strong_count(&source), 1);
    }

    #[test]
    fn understands_requests() {
        let parse = |range| Request::parse(range).unwrap().range;
        assert_eq!(parse("GET /a HTTP/1.1\r\n\r\n"), None);
        assert_eq!(
            parse("GET /a HTTP/1.1\r\nRange: bytes=5-9\r\n\r\n"),
            Some((5, Some(9)))
        );
        assert_eq!(
            parse("GET /a HTTP/1.1\r\nRANGE: bytes=5-\r\n\r\n"),
            Some((5, None))
        );
        assert_eq!(Request::parse("POST /a HTTP/1.1\r\n\r\n"), None);
        assert_eq!(Request::parse(""), None);
    }

    #[test]
    fn finds_the_folder() {
        let expected = Some(PathBuf::from("/Volumes/TC004 Mini"));
        assert_eq!(
            mount_point("/dev/disk11\t\t/Volumes/TC004 Mini\n"),
            expected
        );
        // The older command pads its columns.
        let older = "/dev/disk11         \t                               \t/Volumes/TC004 Mini\n";
        assert_eq!(mount_point(older), expected);
        assert_eq!(mount_point("/dev/disk11\n"), None);
    }

    #[test]
    fn picks_only_matching_devices() {
        let info = "framework       : 700\n\
            ================================================\n\
            image-path      : /Users/me/other.dmg\n\
            /dev/disk4\tGUID_partition_scheme\t\n\
            /dev/disk4s1\tApple_HFS\t/Volumes/Other\n\
            ================================================\n\
            image-path      : http://127.0.0.1:5000/abc/tc004-mini.iso\n\
            image-type      : read-only\n\
            /dev/disk9\t\t/Volumes/TC004 Mini\n\
            /dev/disk9s1\t\t\n";
        let url = "http://127.0.0.1:5000/abc/tc004-mini.iso";
        assert_eq!(device(info, url).unwrap().as_deref(), Some("/dev/disk9"));
        assert!(device(&info.replace("abc", "def"), url).unwrap().is_none());
        assert!(
            device(&info.replace("tc004-mini", "backup-tc004-mini"), url)
                .unwrap()
                .is_none()
        );
        assert!(device(&info.repeat(2), url).is_err());
        assert!(device(&info.replace("disk9", "disk9s1"), url).is_err());
        assert!(!valid_image_url(url));
        assert!(valid_image_url(&url.replace("abc", &secret().unwrap())));
    }
}

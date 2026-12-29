//! Shows the camera's photos as a read-only disc in Finder.
//!
//! macOS can open a disk image from a web address. We serve one from this computer
//! and make it up as macOS reads it: folders come from the camera's file list, and
//! a photo is fetched when something opens it. This needs no extra software, and
//! Finder treats the result like any other drive.

use crate::camera::{self, Camera};
use crate::disc::{self, Disc, File};
use anyhow::{Context, Result, bail};
use nusb::DeviceId;
use std::collections::VecDeque;
use std::io::{self, Read};
use std::net::Ipv4Addr;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::Mutex;
use tokio::time::sleep;

const LABEL: &str = "TC004 Mini";
const IMAGE: &str = "tc004-mini.iso";
/// macOS reads a photo in small pieces, so keep the latest ones in memory, up to
/// this many bytes. That is about 900 photos.
const KEEP: usize = 64 << 20;
/// The most to send at once.
const CHUNK: u64 = 1 << 20;

/// Show the camera in Finder once, and explain how to finish.
pub async fn once(camera: Camera) -> Result<()> {
    let count = camera.items.len();
    let mut stop = Stop::new()?;
    let end = mount(camera, &mut stop, |folder| {
        println!("Finder now shows {count} photo(s) on the drive \"{LABEL}\".");
        println!("Location: {}", folder.display());
        println!("Keep this running. To finish, eject the drive or press Ctrl-C.");
    });
    match end.await? {
        End::Ejected | End::Stopped => println!("Ejected. You can unplug the camera."),
        End::Unplugged => println!("The camera was unplugged or turned off."),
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

/// Why the drive went away.
pub enum End {
    Ejected,
    Unplugged,
    Stopped,
}

/// Show the camera in Finder until something ends it. Calls `ready` with its folder.
pub async fn mount(camera: Camera, stop: &mut Stop, ready: impl FnOnce(&Path)) -> Result<End> {
    let connection = camera.connection;
    let source = Arc::new(Source::new(camera)?);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    // Other accounts on this Mac can reach the server too, so make the path a secret.
    let path = format!("/{}/{IMAGE}", secret()?);
    let url = format!("http://{}{path}", listener.local_addr()?);
    tokio::spawn(serve(listener, path, source.clone()));

    // Only one program can hold the camera, and that is us. Any other disc of ours
    // was left behind by a crash.
    detach(is_ours).await;
    let result = show(&url, connection, stop, ready).await;
    let gone = detach(|other| other == url).await;

    // This waits for a download in progress. Cutting one short confuses the camera.
    if let Some(camera) = source.photos.lock().await.camera.take()
        && let Err(error) = camera.close().await
        && !matches!(result, Ok(End::Unplugged))
    {
        eprintln!("Warning: the camera did not disconnect cleanly: {error}");
    }
    if !gone {
        eprintln!("The drive could not be ejected. Eject \"{LABEL}\" in Finder.");
    }
    result
}

async fn show(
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
        end = wait(&folder, connection) => Ok(end),
        () = &mut stop => Ok(End::Stopped),
    }
}

/// Eject any drive of ours, whichever process made it. Returns whether there was one.
pub async fn eject() -> Result<bool> {
    let info = run("/usr/bin/hdiutil", &["info"]).await?;
    if devices(&info, is_ours).is_empty() {
        return Ok(false);
    }
    if !detach(is_ours).await {
        bail!("could not eject the drive \"{LABEL}\"");
    }
    Ok(true)
}

fn is_ours(url: &str) -> bool {
    url.starts_with("http://127.0.0.1:") && url.ends_with(IMAGE)
}

/// Wait until the drive or the camera is gone.
async fn wait(folder: &Path, connection: Option<DeviceId>) -> End {
    loop {
        sleep(Duration::from_secs(1)).await;
        if !is_mounted(folder).await {
            return End::Ejected;
        }
        if connection.is_some() && camera::connection() != connection {
            return End::Unplugged;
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

/// Eject the disk images whose address matches. Returns whether they are all gone.
async fn detach(matches: impl Fn(&str) -> bool) -> bool {
    let find = async || {
        let info = run("/usr/bin/hdiutil", &["info"]).await?;
        anyhow::Ok(devices(&info, &matches))
    };
    let Ok(found) = find().await else {
        return false;
    };
    if found.is_empty() {
        return true;
    }
    for device in found {
        // Some program may still have a photo open. The drive is read-only, so
        // forcing it out loses nothing. The check below catches any failure.
        if run("/usr/sbin/diskutil", &["eject", &device])
            .await
            .is_err()
        {
            let _ = run("/usr/bin/hdiutil", &["detach", "-force", &device]).await;
        }
    }
    find().await.is_ok_and(|left| left.is_empty())
}

/// Pick matching devices from the output of `hdiutil info`.
fn devices(info: &str, matches: impl Fn(&str) -> bool) -> Vec<String> {
    let mut found = Vec::new();
    let mut wanted = false;
    for line in info.lines() {
        if let Some((key, value)) = line.split_once(':')
            && key.trim() == "image-path"
        {
            wanted = matches(value.trim());
        } else if wanted && line.starts_with("/dev/") {
            // The first device is the whole disk. Any others are parts of it.
            found.extend(line.split_whitespace().next().map(str::to_owned));
            wanted = false;
        }
    }
    found
}

pub async fn run(program: &str, arguments: &[&str]) -> Result<String> {
    let output = Command::new(program)
        .args(arguments)
        .kill_on_drop(true)
        .output()
        .await
        .with_context(|| format!("could not run {program}"))?;
    if !output.status.success() {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn secret() -> io::Result<String> {
    let mut bytes = [0; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(format!("{:032x}", u128::from_ne_bytes(bytes)))
}

/// The disc, and the camera that its photos come from.
struct Source {
    disc: Disc,
    photos: Mutex<Photos>,
}

struct Photos {
    camera: Option<Camera>,
    /// Photos fetched lately, newest last.
    recent: VecDeque<(usize, Arc<[u8]>)>,
}

impl Source {
    fn new(camera: Camera) -> Result<Self> {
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
        Ok(Self {
            disc: Disc::new(LABEL, &files, disc::date(now))?,
            photos: Mutex::new(Photos {
                camera: Some(camera),
                recent: VecDeque::new(),
            }),
        })
    }

    async fn read(&self, start: u64, length: usize) -> Result<Vec<u8>> {
        let mut contents = Vec::new();
        for index in self.disc.files_in(start, length) {
            // The camera can do only one thing at a time, so take turns.
            contents.push(self.photos.lock().await.get(index).await?);
        }
        Ok(self.disc.read(start, length, &contents))
    }
}

impl Photos {
    async fn get(&mut self, index: usize) -> Result<Arc<[u8]>> {
        if let Some((_, photo)) = self.recent.iter().find(|(i, _)| *i == index) {
            return Ok(photo.clone());
        }
        let camera = self.camera.as_ref().context("the camera is closed")?;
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

/// A small web server, with just enough HTTP for macOS to read a disk image.
async fn serve(listener: TcpListener, path: String, source: Arc<Source>) {
    let path: Arc<str> = path.into();
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let (path, source) = (path.clone(), source.clone());
                tokio::spawn(async move {
                    // macOS reconnects if a connection breaks, so nothing is lost.
                    let _ = answer(stream, &path, &source).await;
                });
            }
            // Such as too many open files. It may pass.
            Err(_) => sleep(Duration::from_millis(100)).await,
        }
    }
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
        let mut at = start;
        while request.wants_body && at < end {
            let length = (end - at).min(CHUNK);
            match source.read(at, length as usize).await {
                Ok(bytes) => reply.extend(bytes),
                Err(error) => {
                    eprintln!("Warning: {error:#}");
                    if at == start {
                        return refuse(&mut stream, "500 Internal Server Error").await;
                    }
                    // Too late to say so, but closing early shows that it failed.
                    return Ok(());
                }
            }
            stream.write_all(&reply).await?;
            reply.clear();
            at += length;
        }
        stream.write_all(&reply).await?;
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
        let photo: Vec<u8> = (0..70_000_u32).map(|i| (i % 251) as u8).collect();
        std::fs::create_dir(folder.path().join("IR202612")).unwrap();
        std::fs::write(folder.path().join("IR202612/a.jpeg"), &photo).unwrap();

        let source = Arc::new(Source::new(simulated(folder.path()).await).unwrap());
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, "/secret/x.iso".into(), source.clone()));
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
        assert!(whole.windows(photo.len()).any(|w| w == photo));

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
        assert_eq!(devices(info, |url| url.ends_with(IMAGE)), ["/dev/disk9"]);
        assert!(devices(info, |_| false).is_empty());
    }
}

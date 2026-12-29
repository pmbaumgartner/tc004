#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.14"
# dependencies = ["gphoto2", "mfusepy"]
# ///
"""Mount a TOPDON TC004 Mini as a read-only volume in Finder.

Run it, then eject the volume or press Ctrl-C to stop. Needs macFUSE.
Photos are listed once, at startup. Remount to see new ones.
"""

import argparse
import contextlib
import errno
import os
import stat
import subprocess
import sys
import threading
import time
from pathlib import Path

# macFUSE's libfuse 2 API has the struct layout that mfusepy expects.
os.environ.setdefault("FUSE_LIBRARY_PATH", "/usr/local/lib/libfuse.2.dylib")

import gphoto2 as gp
import mfusepy as fuse

USB_NAME = "Raysentek MTP"
VOLUME_NAME = "TC004 Mini"
BLOCK_SIZE = 4096


def camera_connected():
    """Check macOS's USB list, which does not disturb the open MTP session."""
    result = subprocess.run(
        ["/usr/sbin/ioreg", "-p", "IOUSB", "-l", "-w0"],
        capture_output=True,
        text=True,
        errors="replace",
        close_fds=False,  # Lets Python use posix_spawn; macFUSE dislikes fork.
    )
    # If the check itself fails, assume the camera is still there.
    return result.returncode != 0 or USB_NAME in result.stdout


class CameraFS(fuse.Operations):
    use_ns = True

    def __init__(self, camera):
        self.camera = camera
        self.lock = threading.Lock()
        self.dirs = {"/": []}
        self.files = {}  # path -> (camera folder, name, size, mtime in ns)
        self.cache = {}
        self.started = time.time_ns()
        # Each storage has an ugly name like store_ffff0001, so hide that level.
        names = {"/"}
        for storage in camera.folder_list_folders("/").keys():  # noqa: SIM118
            self._scan(f"/{storage}", "/", names)

    @staticmethod
    def _reserve(path, names):
        key = path.lower()
        if key in names:
            raise ValueError(f"More than one camera item uses {path}")
        names.add(key)

    def _scan(self, folder, path, names):
        for name in self.camera.folder_list_files(folder).keys():  # noqa: SIM118
            # Keep the parent object: its .file is freed along with it.
            details = self.camera.file_get_info(folder, name)
            info = details.file
            full = os.path.join(path, name)
            self._reserve(full, names)
            self.files[full] = (folder, name, info.size, info.mtime * 10**9)
            self.dirs[path].append(name)
        for name in self.camera.folder_list_folders(folder).keys():  # noqa: SIM118
            full = os.path.join(path, name)
            if full not in self.dirs:
                self._reserve(full, names)
                self.dirs[full] = []
                self.dirs[path].append(name)
            self._scan(f"{folder}/{name}", full, names)

    def getattr(self, path, fh=None):
        # The mount is read-only, but copies inherit these modes, so keep them normal.
        common = {"st_uid": os.getuid(), "st_gid": os.getgid()}
        if path in self.dirs:
            mode, links, size, mtime = stat.S_IFDIR | 0o755, 2, 0, self.started
        elif path in self.files:
            _, _, size, mtime = self.files[path]
            mode, links = stat.S_IFREG | 0o644, 1
        else:
            raise fuse.FuseOSError(errno.ENOENT)
        return common | {
            "st_mode": mode,
            "st_nlink": links,
            "st_size": size,
            "st_blocks": (size + 511) // 512,
            "st_atime": mtime,
            "st_mtime": mtime,
            "st_ctime": mtime,
            "st_birthtime": mtime,
        }

    def readdir(self, path, fh):
        if path not in self.dirs:
            raise fuse.FuseOSError(errno.ENOENT)
        return [".", "..", *self.dirs[path]]

    def open(self, path, flags):
        if path not in self.files:
            raise fuse.FuseOSError(errno.ENOENT)
        if flags & os.O_ACCMODE != os.O_RDONLY:
            raise fuse.FuseOSError(errno.EROFS)
        return 0

    def read(self, path, size, offset, fh):
        return self._load(path)[offset : offset + size]

    def _load(self, path):
        with self.lock:
            if path not in self.cache:
                folder, name, _, _ = self.files[path]
                try:
                    file = self.camera.file_get(folder, name, gp.GP_FILE_TYPE_NORMAL)
                    self.cache[path] = bytes(file.get_data_and_size())
                except gp.GPhoto2Error as error:
                    print(f"Could not read {path}: {error}", file=sys.stderr)
                    raise fuse.FuseOSError(errno.EIO) from error
            return self.cache[path]

    def statfs(self, path):
        used = sum(size for _, _, size, _ in self.files.values())
        return {
            "f_bsize": BLOCK_SIZE,
            "f_frsize": BLOCK_SIZE,
            "f_blocks": used // BLOCK_SIZE + 1,
            "f_bfree": 0,
            "f_bavail": 0,
            "f_files": len(self.files) + len(self.dirs),
            "f_namemax": 255,
        }


def unmount_when_unplugged(mountpoint):
    while camera_connected():
        time.sleep(2)
    print("Camera disconnected. Unmounting.", flush=True)
    subprocess.run(
        ["/usr/sbin/diskutil", "unmount", "force", str(mountpoint)], close_fds=False
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--mountpoint", type=Path, default=Path("/Volumes") / VOLUME_NAME
    )
    parser.add_argument("--debug", action="store_true", help="log every FUSE request")
    args = parser.parse_args()

    if os.path.lexists(args.mountpoint):
        sys.exit(f"{args.mountpoint} already exists. Is the camera already mounted?")
    if not camera_connected():
        sys.exit("No TC004 Mini found. Plug it in and turn it on.")

    camera = gp.Camera()
    try:
        camera.init()
    except gp.GPhoto2Error as error:
        sys.exit(
            f"Could not open the camera: {error}\nQuit Photos and Image Capture, replug it, and try again."
        )

    try:
        try:
            fs = CameraFS(camera)
        except ValueError as error:
            sys.exit(str(error))
        print(f"Mounting {len(fs.files)} photos at {args.mountpoint}", flush=True)
        threading.Thread(
            target=unmount_when_unplugged, args=(args.mountpoint,), daemon=True
        ).start()
        fuse.FUSE(
            fs,
            str(args.mountpoint),
            foreground=True,
            nothreads=True,
            debug=args.debug,
            ro=True,
            backend="fskit",
            local=True,  # Otherwise Finder treats it as a network volume.
            volname=VOLUME_NAME,
        )
    finally:
        # This fails if the camera is already unplugged.
        with contextlib.suppress(gp.GPhoto2Error):
            camera.exit()


if __name__ == "__main__":
    main()

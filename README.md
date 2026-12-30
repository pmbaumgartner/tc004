# tc004

Show the photos on a TOPDON TC004 Mini thermal camera in Finder.

The camera appears as a read-only drive. You can browse, open and copy the photos as
usual. You do not need macFUSE or any other driver.

The tool can also read the temperatures hidden inside each photo.

## Show the camera in Finder

Plug in the camera, turn it on, and run:

```bash
tc004
```

The drive is called "TC004 Mini". Keep the command running while you use it. To
finish, eject the drive in Finder or press Ctrl-C.

Nothing on the camera is changed. Photos are read from it only when something opens
them, so the drive appears quickly. The drive shows the photos that were on the camera
when it appeared. To see newer ones, eject it and run `tc004` again.

This part works only on macOS.

## Show it automatically

`tc004 watch` waits in the background and shows the drive each time you plug in the
camera. After you eject the drive, it stays away until you plug the camera in again.

To start it now and each time you log in, [install](#install) `tc004` with Homebrew
and run:

```bash
brew services start pmbaumgartner/tap/tc004
```

To turn it off, run the same command with `stop` instead of `start`. To restart it,
use `restart`.

Problems appear as notifications and in `$(brew --prefix)/var/log/tc004.log`.

`tc004 watch` stops the macOS camera service
[without asking](#if-macos-is-using-the-camera) only when it can confirm the
service holds just this camera. If it cannot tell, it waits and tries again.

## Copy all photos at once

```bash
tc004 import
```

New photos go to `~/Pictures/TC004-Mini`, in the same month folders as on the camera.
Existing photos are never overwritten. For a file of the same size, `tc004` reads
the photo from the camera again and compares the contents before skipping it.
If an import is interrupted, run it again to continue.

If a photo differs from your copy or the camera cannot list an item, the import
keeps the readable photos and reports a failure. The importer refuses to follow
links in the camera's month folders. If two camera files have the same path,
`tc004` reports the conflict before mounting or copying.

Only one program can use the camera, so this ejects the drive first. If `tc004 watch`
ejected the drive for this import, it brings the drive back afterwards. A drive
you ejected yourself stays ejected.

## Get the temperatures

Each photo contains a 128 × 128 grid of temperatures. This command saves a
color heatmap and its full temperature grid in one TIFF beside each photo.

```bash
tc004 convert ~/Pictures/TC004-Mini
```

Open the TIFF in Preview or use Quick Look in Finder. Dark colors show the
coldest areas and light colors show the hottest. Each image uses its own
temperature range, so the same color can mean different temperatures in two
photos. The image description gives the range in degrees Celsius.

Use `tc004 import --tiff` to convert while importing. Add `--csv` to either
command to save the temperature grid as a separate CSV file.

The CSV has 128 rows and 128 comma-separated values per row, with no header.
Rows run from top to bottom and columns from left to right, matching the
TIFF. Each value is a temperature in degrees Celsius rounded to two decimal
places. Estimated readings use the same format as measured readings.

Keep the original JPEG. It contains the camera's raw readings. To move a TIFF,
copy the file directly. Rewriting it with an image tool can keep the heatmap
and its caption while dropping all the temperatures.

Both commands check existing exports byte for byte against a fresh conversion.
Matching files stay untouched. If a file differs, the command reports a failure
and leaves it alone. Use `--force` to replace the requested exports after saving
any edits you want to keep. It never replaces an original JPEG.

If two photos would produce the same output, rename one before converting.
For example, `room.jpg` and `room.jpeg` both need `room.tiff`. Even with
`--force`, the command rejects this conflict before writing anything.

### Read the embedded temperatures

The main image is an 8-bit RGB heatmap. This is what
`tifffile.imread("room.tiff")` returns. The first SubIFD (tag 330) holds the
temperature grid as 32-bit floating-point values in degrees Celsius. Both
images are upright and line up pixel for pixel.

Install the Python packages with `python -m pip install tifffile numpy`.
This example reads the full grid and excludes estimated pixels from the mean.

```python
import json

import numpy as np
import tifffile

with tifffile.TiffFile("room.tiff") as tif:
    preview = tif.pages[0]
    if not preview.subifds:
        raise ValueError("Missing embedded grid. Reconvert the original JPEG.")
    thermal = preview.pages[0]
    metadata = json.loads(thermal.description)
    if metadata["schema_version"] != 2 or metadata["temperature_unit"] != "Celsius":
        raise ValueError("Unsupported temperature metadata")
    grid = thermal.asarray()
    if grid.dtype != np.float32 or grid.shape != preview.shape[:2]:
        raise ValueError("Expected one float32 temperature per preview pixel")

measured = np.ones(grid.shape, dtype=bool)
for x, y in metadata["estimated_pixels"]:
    measured[y, x] = False

print("Mean of measured pixels (°C)", grid[measured].mean())
print("Full range including estimates (°C)", grid.min(), grid.max())
```

The main image has a readable caption and standard tags for the camera and
software. For camera filenames such as `IR20261229111017.jpeg`, `tc004` reads
the local capture time from the name and stores it in EXIF `DateTimeOriginal`
and TIFF `DateTime`. The camera supplies no time zone. If the name lacks a
valid date and time, `tc004` omits both tags.

The SubIFD's `ImageDescription` holds one JSON document (schema version 2).
It records the source filename, SHA-256 of the entire original JPEG, temperature
unit, decoder version and clockwise rotation. The `estimated_pixels` list
identifies readings filled in from neighbors. Each pair is `[x, y]` after
rotation. The top left is `[0, 0]`, x increases to the right and y increases
downward. Use `grid[y, x]` to read the value.

`preview.range_celsius` gives the minimum and maximum temperatures.
`preview.rgb_stops` lists the Inferno colors at equal intervals across that
range. The exporter interpolates each RGB channel linearly and uses the
middle color for a uniform scene.

`repair.reading_shift` counts readings and `repair.block_shift_bytes`
gives the signed correction to the misplaced block. A negative value means
the bytes moved earlier in the file. Zero means no block repair was applied.
`emissivity` is `null` because the photo does not record it.

### Measurement limits

- The camera takes the JPEG picture and the temperatures at slightly different
  moments. The TIFF heatmap is drawn directly from the readings.
- One or two readings per photo are missing. They are filled in from their neighbors.
- The photo does not record the emissivity setting. Shiny surfaces may read wrong.

## Install

With [Homebrew](https://brew.sh):

```bash
brew install pmbaumgartner/tap/tc004
```

This downloads a ready-made program for Apple silicon and Intel Macs.

To update it later:

```bash
brew update
brew upgrade pmbaumgartner/tap/tc004
```

If you use `tc004 watch` in the background, restart it after an update:

```bash
brew services restart pmbaumgartner/tap/tc004
```

To build it yourself, install [Rust](https://rustup.rs) 1.90 or later and run this
from this folder:

```bash
cargo install --locked --path .
```

## If macOS is using the camera

macOS has a service called `ptpcamerad` that often takes the camera for itself.
`tc004` then asks if it may stop the service. macOS restarts it when needed. Say no
if Photos or Image Capture is importing from another device.

To skip the question, for example in a script, add `--stop-camera-service`.

## How the drive works

macOS can open a disk image from a web address. `tc004` runs a small web server that
only this Mac can reach, and offers a CD image (ISO 9660) that it makes up as macOS
reads it. The code is in `src/mount.rs` and `src/disc.rs`.

If `tc004` crashes, the drive stays in Finder but its photos stop opening. Eject it,
or run `tc004` again to replace it. On macOS, `tc004` keeps two lock files in
`~/Library/Application Support/tc004`. They coordinate imports and identify
the exact image to eject after a crash.

## Tested with

One camera, 35 photos, and macOS 27 on Apple silicon. Older versions of macOS, Linux
and Windows are untested.

The photo format and the camera's bugs are described in `src/thermal.rs`.

## Release a new version

1. Change `version` in `Cargo.toml`. Run `cargo build` to update `Cargo.lock`, then
   commit both files and push them.
2. Push a tag that matches the version:

   ```bash
   git tag -a v0.2.0 -m "tc004 0.2.0"
   git push origin v0.2.0
   ```

   GitHub then runs the tests, builds the program and publishes the download. The
   steps are in `.github/workflows/release.yml`.
3. When the workflow finishes, copy the checksum from its summary.
4. In [homebrew-tap](https://github.com/pmbaumgartner/homebrew-tap), open
   `Formula/tc004.rb`. Change the version in `url`, replace `sha256`, then commit and push.

## License

[MIT](LICENSE)

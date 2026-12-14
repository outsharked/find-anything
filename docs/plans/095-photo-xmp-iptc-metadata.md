# Photo keywords and captions (XMP / IPTC)

## Overview

Image extraction indexed only EXIF: camera make and model, exposure, dates. The words people
search photos for (keywords, captions, titles, places) live in XMP and IPTC instead, where every
photo manager writes them: Lightroom, digiKam, Photo Mechanic, exiftool, and AI taggers. A photo
tagged "tram, street" and captioned "A yellow tram climbs a hill in Alfama" could only be found
by its file name.

This adds a reader for those blocks to the media extractor, so their text joins the image's
metadata line and is searchable.

## Design Decisions

- **Container-aware, bounded reading.** JPEG: walk segments from SOI up to SOS (APP1 XMP, APP13
  Photoshop IRB → IPTC 0x0404); image data is never read. PNG: walk chunks, seeking past `IDAT`,
  reading `iTXt` keyed `XML:com.adobe.xmp` (exiftool may write it after the image data, so the
  whole chunk list is walked, cheaply). Anything else (TIFF, WebP, HEIC, RAW): search the first
  4 MB for an `<x:xmpmeta>` packet. Each block is capped at 4 MB.
- **Namespace-resolved XMP parsing** (`quick-xml` `NsReader`, already a workspace dependency via
  the epub and office extractors), so non-standard prefixes still match. Both the long form
  (`<dc:subject><rdf:Bag><rdf:li>…`) and the short attribute form
  (`<rdf:Description photoshop:City="…">`) are read.
- **Fields kept:** `dc:subject`, `dc:description`, `dc:title`, `photoshop:Headline`,
  `Iptc4xmpCore:Location`, `photoshop:City/State/Country`; IPTC 2:25, 2:120, 2:5, 2:105, 2:92,
  2:90, 2:95, 2:101. Not kept: creator/rights (not what people search for, and often boilerplate),
  `lr:hierarchicalSubject` (duplicates `dc:subject` with pipes).
- **Merged, not duplicated.** XMP and IPTC usually hold the same values; they are merged
  case-insensitively, XMP first. Output tags: `[IMAGE:keywords] a, b`, `[IMAGE:description] …`,
  `[IMAGE:title] …`, `[IMAGE:headline] …`, `[IMAGE:location] most-specific, …, country`.
- **Placed first on the metadata line**, ahead of EXIF, so snippets show them.
- **Never fails extraction.** Unreadable, truncated or malformed metadata yields what could be
  read (or nothing); EXIF and the header fallback carry on as before.
- **IPTC text:** UTF-8 when record 1:90 says so or the bytes are valid UTF-8; else Latin-1.
- **Compressed PNG `iTXt`** is skipped (rare; would need zlib).

## Implementation

`crates/extractors/media/src/photo_meta.rs`: `read(path) -> PhotoMeta`, `PhotoMeta::parts()`.
`extract_image` prepends the parts to the EXIF parts, the header-fallback parts, or uses them
alone in place of "no metadata available".

## Files Changed

- `crates/extractors/media/src/photo_meta.rs`: new
- `crates/extractors/media/src/lib.rs`: `extract_image` uses it; fixture tests
- `crates/extractors/media/Cargo.toml`: `quick-xml`
- `crates/extractors/media/testdata/xmp_iptc_sample.jpg`, `xmp_sample.png`: exiftool-written
  fixtures
- `crates/extract-types/src/index_line.rs`: `SCANNER_VERSION` 8 → 9

## Testing

- Unit tests with synthetic JPEG/PNG/TIFF-ish files: XMP+IPTC merge, PNG XMP after `IDAT`,
  bounded packet search, Latin-1 IPTC, entity handling, junk/truncated input, malformed XMP.
- Extractor tests with real exiftool-written JPEG and PNG fixtures: tags lead the line, EXIF and
  the dimensions fallback are still present.
- Manual: real tagged photos (an 11 MB motion photo with embedded video included).

## Breaking Changes

None. Already-indexed images keep their old metadata line until re-read: `find-scan --upgrade`
re-indexes everything below `SCANNER_VERSION` 9; `find-scan <dir>` re-indexes one directory.

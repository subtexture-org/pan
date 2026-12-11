# Pan file layout

Where Pan puts every file, and the rules the names follow. This is what
`pand` writes.

You do not need this document to use Pan: every path is recorded in the
graph, and files are fetched through `pand`. It is for people who back up,
inspect or repair a store.

## The tree

A store has two roots. The **store root** is the store's folder: the folder
listed in `config.yml`, or `<repo>/.pan` for a git-lex soul repository. The
**media root** holds the media and the records about it. It sits inside the
store root unless a media volume is configured.

```
<store root>/
├── pan.yml                         optional: the store's org and name
└── _ignore/                        runtime data; never committed to git
    ├── ImageSet/                   one file per set of images
    │   └── portraits.nq
    ├── VideoSet/                   one file per set of videos
    │   └── short-film.nq
    ├── oxigraph/                   the graph
    ├── hnsw/<model>/               one vector index per model: index.usearch, keymap.json
    ├── trash/<id>/                 one folder per deleted image or video
    │   ├── trashed.json
    │   ├── statements.nq
    │   ├── files/…
    │   └── vectors/<index>/<key>.npy
    └── media/                      the media root, when no volume is configured

<media root>/                       <store root>/_ignore/media, or <media_volume>/<org>/<store>/pan
├── image/
│   ├── img/                        PIXELS: the pictures and their renditions
│   │   ├── original/YYYY/MM/DD/
│   │   │   └── 20260916-101500-abcd2345.jpg
│   │   ├── source/YYYY/MM/DD/
│   │   │   └── 20260916-101500-abcd2345.png
│   │   └── jpg/YYYY/MM/DD/
│   │       └── 20260916-101500-abcd2345_512.jpg
│   └── enrichment/                 MODEL OUTPUT: records about the pictures
│       ├── caption/YYYY/MM/DD/
│       │   └── 20260916-101500-abcd2345.caption.qwen3-8-27b.nq
│       ├── segment/YYYY/MM/DD/
│       │   ├── 20260916-101500-abcd2345.segment.sam3.nq
│       │   └── 20260916-101500-abcd2345.segment.sam3.json
│       ├── pose/YYYY/MM/DD/
│       │   ├── 20260916-101500-abcd2345.pose.rtmw-x-l.nq
│       │   └── 20260916-101500-abcd2345.pose.rtmw-x-l.png
│       ├── depth/YYYY/MM/DD/
│       │   ├── 20260916-101500-abcd2345.depth.depth-anything-v2-base.nq
│       │   ├── 20260916-101500-abcd2345.depth.depth-anything-v2-base.png
│       │   └── 20260916-101500-abcd2345.depth.depth-anything-v2-base.json
│       ├── face/YYYY/MM/DD/
│       │   ├── 20260916-101500-abcd2345.face.buffalo-l.nq
│       │   ├── 20260916-101500-abcd2345.face.buffalo-l.json
│       │   └── 20260916-101500-abcd2345.face.buffalo-l.efgh6789.npy
│       └── embed/YYYY/MM/DD/
│           ├── 20260916-101500-abcd2345.embed.qwen3-vl-embedding-2b.nq
│           ├── 20260916-101500-abcd2345.embed.qwen3-vl-embedding-2b.npy
│           └── 20260916-101500-abcd2345.embed.qwen3-vl-embedding-2b.json
└── video/
    └── img/
        ├── source/YYYY/MM/DD/
        │   └── 20260916-101500-ijkl2345.mp4
        └── jpg/YYYY/MM/DD/
            └── 20260916-101500-ijkl2345_512.jpg
```

`img/` holds media. `enrichment/` holds what models said about it. One glob
finds all of either, and neither side needs to know the other's folder
names.

## Each folder

- **`_ignore/ImageSet/`, `_ignore/VideoSet/`** — one N-Quads file per set,
  named by the set's id, in a folder named for the set's class. A set's file
  holds its id, its created date, and optionally a title, a description and
  an updated date. It keeps no member list: membership is `pan:relatedToId`
  on the member, written into the member's XMP and the graph. On every open
  the store reads these files and rewrites the set nodes in the graph from
  them. A file that says anything else, or describes a second node, stops
  the store from opening. A set comes to be either by request or on arrival:
  a file whose XMP names `<pan/ImageSet/id>` makes the set if none has that
  id. A set id is 1 to 200 characters.
- **`_ignore/oxigraph/`** — the graph database. It always stays in the store
  root, also when a media volume is configured.
- **`_ignore/hnsw/<model>/`** — one vector index per model, as
  `index.usearch` and `keymap.json`. It can be rebuilt from the `.npy` files
  under the media root.
- **`_ignore/trash/<id>/`** — one deleted image or video. `trashed.json`
  says what it was, when it was deleted and by whom. `statements.nq` holds
  its statements. `files/` holds each of its files at the path it had under
  the media root. `vectors/` holds its vectors, one folder per index. The
  folder is removed after `trash_keep_days`.
- **`img/original/`** — the file exactly as it arrived, when it was not a
  PNG (JPEG, WebP, GIF, TIFF). Kept for the record. Nothing reads it again.
  A PNG arrival has no entry here.
- **`img/source/`** — the image Pan works from. Always PNG. Pan's XMP is
  written inside it, and every stage reads this file and no other. When the
  arrival was not PNG, this is the decoded pixels written as PNG. The image
  carries `pan:sourceFile`, the path of the file it was made from: the
  `img/original/` file when the arrival was converted, its own path when the
  arrival was already PNG. For a video, `video/img/source/` holds the file
  as delivered, with Pan's XMP in a box at its end.
- **`img/jpg/`** — derived JPEG renditions. There is one, the thumbnail,
  with a long edge of at most 512 pixels. A video's thumbnail is its first
  frame.
- **`enrichment/caption/`** — one record per caption run: the reference,
  the Caption record, and the model's whole answer verbatim.
- **`enrichment/pose/`** — one record per pose run, one Pose record per
  person, plus the model's skeleton overlay as a PNG beside it.
- **`enrichment/segment/`** — one record per segmentation run, one Region
  record per thing outlined, and the server's whole answer as `.json`.
- **`enrichment/depth/`** — one record per depth run with one Depth record,
  the depth map as an 8-bit grayscale PNG beside it (bright is near: 255 is
  the nearest point, 0 the farthest, normalized per image from the record's
  min and max), and everything else the server said as `.json`.
- **`enrichment/face/`** — one record per face run with one Face record per
  face found, the server's whole answer as `.json`, and one `.npy` identity
  vector per face. A face's vector file carries the Face record's id before
  the extension: `<source file name>.face.<model>.<face id>.npy`.
- **`enrichment/embed/`** — one record per image per vector model, holding
  the reference and its Embedding record (id, model, dim, precision,
  provider, producedDate, vectorPath), the `.npy` vector it names beside it,
  and the details as `.json`. Every stage that writes one vector per image
  writes here, each under its own model name: `embed`, `dino`,
  `color-light`, `pose-geo`, `face-primary` and `face-affect`. The
  searchable copy lives in the store's index; these files are the rebuild
  source.

Where a stage saves the server's own answer as `.json`, the reference in the
graph names it with `pan:modelReplyPath`.

Videos have no `enrichment/` folder, because the stages run on images only.

## Records are N-Quads

A record file is N-Quads, `.nq`: one statement per line, the same statements
the graph holds, serialized. Every line names the store's one named graph in
its fourth column. For a store with no squad and user that graph is
`<https://subtexture.org/pan/NamedGraph/pan>`. A query with no `GRAPH` clause
reads it.

## Naming rules

**The stem.** `YYYYMMDD-HHMMSS-<id>`: the date and time the file was stored,
in system local time, and its eight-character Pan id. The id is the same one
the graph uses, `<pan/Image/abcd2345>`. Readers never parse the stem; the
graph's `pan:mediaPath` is the path.

**Sizes are suffixes, never folders.** A derived rendition carries its long
edge in the file name: `_512`. There is no `thumbnail/` folder. A folder
names a format (`jpg/`); the suffix names the size.

**Enrichment files.** Every file a stage writes is named
`<source file name>.<stage>.<model>.<ext>`: the picture it is about, the
stage folder it is in, the model that ran, and the kind of file. The stage
is one of `caption`, `segment`, `pose`, `depth`, `face`, `embed`. The model
is the label Pan derives from the `model:` name in `config.yml`: lowercase
letters, digits and single dashes. The extension is `nq` for the record,
`json` for the server's answer, `png` for a map or an overlay, `npy` for a
vector.

**Date shards everywhere.** Every per-file path sits under `YYYY/MM/DD/` of
the file's stored date, so no folder ever holds more than one day's media.

## What the graph knows

Every path in the graph (`pan:mediaPath`, `pan:path`, `pan:vectorPath`) is
relative to the media root, and the media root is a fact on the store's own
node (`pan:mediaRoot`). A reader resolves a path by joining the two; it
never guesses from a naming convention.

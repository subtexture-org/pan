//! What `pan import` reads: a folder of pictures, or Parquet files of the
//! kind Hugging Face datasets ship, one picture per row.
//!
//! A folder is walked for image files (png, jpg, jpeg, webp, gif, tif,
//! tiff), in name order. A `.parquet` file, or a folder holding any, is read
//! row by row: the image column holds the picture, either as bytes or as a
//! struct with a `bytes` field (the Hugging Face `Image` feature), and two
//! optional text columns give a title and a description.
//!
//! Shuffled, a folder's files come in random order. Parquet is read one row
//! group at a time, so shuffling takes the files, the row groups in each and
//! the rows in each group in random order: never more than one row group is
//! held in memory.

use anyhow::{anyhow, Context, Result};
use parquet::file::reader::{FileReader, SerializedFileReader};
use parquet::record::{Field, Row};
use rand::seq::SliceRandom;
use std::fs;
use std::path::{Path, PathBuf};

const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp", "gif", "tif", "tiff"];

/// Where the pictures come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Files(Vec<PathBuf>),
    Parquet(Vec<PathBuf>),
}

/// Which Parquet columns hold what. `title` and `description` are read only
/// when the file has them.
#[derive(Debug, Clone)]
pub struct Columns {
    pub image: String,
    pub title: String,
    pub description: String,
}

impl Default for Columns {
    fn default() -> Self {
        Self { image: "image".into(), title: "title".into(), description: "description".into() }
    }
}

/// One picture to put in the Pan.
#[derive(Debug, Clone)]
pub struct Picture {
    /// Where it came from, for messages: a file path, or `file.parquet#row`.
    pub label: String,
    pub bytes: Vec<u8>,
    pub title: Option<String>,
    pub description: Option<String>,
}

fn has_ext(p: &Path, exts: &[&str]) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| exts.contains(&e.to_ascii_lowercase().as_str()))
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for e in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let p = e?.path();
        let hidden = p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with('.'));
        if hidden {
            continue;
        }
        if p.is_dir() {
            walk(&p, out)?;
        } else {
            out.push(p);
        }
    }
    Ok(())
}

/// What `path` is: a Parquet file, a folder with Parquet files in it, or a
/// folder of pictures. Refused when it holds neither.
pub fn source_of(path: &Path) -> Result<Source> {
    if path.is_file() {
        return if has_ext(path, &["parquet"]) {
            Ok(Source::Parquet(vec![path.to_path_buf()]))
        } else {
            Err(anyhow!("{} is not a folder or a .parquet file", path.display()))
        };
    }
    let mut all = Vec::new();
    walk(path, &mut all)?;
    all.sort();
    let parquet: Vec<PathBuf> = all.iter().filter(|p| has_ext(p, &["parquet"])).cloned().collect();
    if !parquet.is_empty() {
        return Ok(Source::Parquet(parquet));
    }
    let files: Vec<PathBuf> = all.into_iter().filter(|p| has_ext(p, IMAGE_EXTENSIONS)).collect();
    if files.is_empty() {
        return Err(anyhow!("{} holds no pictures and no .parquet files", path.display()));
    }
    Ok(Source::Files(files))
}

/// Text of a column, when it is text.
fn text(row: &Row, name: &str) -> Option<String> {
    row.get_column_iter().find(|(n, _)| n.as_str() == name).and_then(|(_, f)| match f {
        Field::Str(s) => Some(s.clone()).filter(|s| !s.trim().is_empty()),
        _ => None,
    })
}

/// The picture's bytes from the image column: bytes, or a struct with a
/// `bytes` field.
fn image_bytes(row: &Row, name: &str) -> Option<Vec<u8>> {
    let (_, f) = row.get_column_iter().find(|(n, _)| n.as_str() == name)?;
    match f {
        Field::Bytes(b) => Some(b.data().to_vec()),
        Field::Group(g) => g.get_column_iter().find_map(|(n, f)| match (n.as_str(), f) {
            ("bytes", Field::Bytes(b)) => Some(b.data().to_vec()),
            _ => None,
        }),
        _ => None,
    }
}

/// Hand each picture to `take`, in order or shuffled, until it returns
/// `false` or the pictures run out. A row with no picture in its image
/// column is reported to `skip` and passed over.
pub fn each_picture(
    source: &Source,
    columns: &Columns,
    shuffle: bool,
    mut take: impl FnMut(Picture) -> Result<bool>,
    mut skip: impl FnMut(&str, &str),
) -> Result<()> {
    let mut rng = rand::thread_rng();
    match source {
        Source::Files(files) => {
            let mut files = files.clone();
            if shuffle {
                files.shuffle(&mut rng);
            }
            for p in files {
                let bytes = match fs::read(&p) {
                    Ok(b) => b,
                    Err(e) => {
                        skip(&p.display().to_string(), &format!("not read: {e}"));
                        continue;
                    }
                };
                if !take(Picture { label: p.display().to_string(), bytes, title: None, description: None })? {
                    return Ok(());
                }
            }
        }
        Source::Parquet(files) => {
            let mut files = files.clone();
            if shuffle {
                files.shuffle(&mut rng);
            }
            for path in files {
                let file = fs::File::open(&path).with_context(|| format!("open {}", path.display()))?;
                let reader = SerializedFileReader::new(file).with_context(|| format!("read {} as Parquet", path.display()))?;
                let has = |name: &str| {
                    reader.metadata().file_metadata().schema_descr().root_schema().get_fields().iter().any(|f| f.name() == name)
                };
                if !has(&columns.image) {
                    return Err(anyhow!("{} has no column named {}; name the image column with --image", path.display(), columns.image));
                }
                let mut groups: Vec<usize> = (0..reader.num_row_groups()).collect();
                if shuffle {
                    groups.shuffle(&mut rng);
                }
                let mut first_row = vec![0usize; reader.num_row_groups()];
                let mut at = 0usize;
                for (g, start) in first_row.iter_mut().enumerate() {
                    *start = at;
                    at += reader.metadata().row_group(g).num_rows() as usize;
                }
                for g in groups {
                    let group = reader.get_row_group(g)?;
                    let mut rows: Vec<(usize, Row)> = group
                        .get_row_iter(None)?
                        .enumerate()
                        .map(|(i, r)| r.map(|r| (first_row[g] + i, r)))
                        .collect::<std::result::Result<_, _>>()
                        .with_context(|| format!("read row group {g} of {}", path.display()))?;
                    if shuffle {
                        rows.shuffle(&mut rng);
                    }
                    for (n, row) in rows {
                        let label = format!("{}#{n}", path.display());
                        let Some(bytes) = image_bytes(&row, &columns.image) else {
                            skip(&label, &format!("no picture in column {}", columns.image));
                            continue;
                        };
                        let picture = Picture {
                            label,
                            bytes,
                            title: text(&row, &columns.title),
                            description: text(&row, &columns.description),
                        };
                        if !take(picture)? {
                            return Ok(());
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

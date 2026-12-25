//! pan import: the same picture is stored once however often it arrives,
//! and Parquet rows come through with their title and description.

use pan::import::{each_picture, source_of, Columns, Source};
use pan::Pan;
use parquet::data_type::{ByteArray, ByteArrayType};
use parquet::file::properties::WriterProperties;
use parquet::file::writer::SerializedFileWriter;
use parquet::schema::parser::parse_message_type;
use std::sync::Arc;

fn png(seed: u8) -> Vec<u8> {
    let img = image::RgbImage::from_fn(8, 6, |x, y| image::Rgb([seed, (x * 20) as u8, (y * 30) as u8]));
    let mut out = Vec::new();
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .unwrap();
    out
}

fn jpeg(seed: u8) -> Vec<u8> {
    let img = image::RgbImage::from_fn(24, 16, |x, y| image::Rgb([seed, (x * 9) as u8, (y * 13) as u8]));
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 92).encode_image(&img).unwrap();
    out
}

#[test]
fn the_same_picture_is_stored_once() {
    let dir = tempfile::tempdir().unwrap();
    let store = Pan::open(dir.path()).unwrap();
    let first = store.put_if_new(&png(1), Some("image/png")).unwrap().unwrap();
    assert_eq!(store.put_if_new(&png(1), Some("image/png")).unwrap().unwrap_err(), first.id);
    // A JPEG is stored as PNG; the same JPEG again is the same picture.
    let j = store.put_if_new(&jpeg(2), Some("image/jpeg")).unwrap().unwrap();
    assert_eq!(store.put_if_new(&jpeg(2), Some("image/jpeg")).unwrap().unwrap_err(), j.id);
    // Another picture is new; plain put still stores every time.
    assert!(store.put_if_new(&png(3), Some("image/png")).unwrap().is_ok());
    assert_ne!(store.put(&png(1), Some("image/png")).unwrap().id, first.id);
}

/// A Parquet file in the Hugging Face shape: `image` a struct with `bytes`
/// and `path`, plus `title` and `caption`. Two row groups; the middle row
/// has no picture.
fn write_parquet(path: &std::path::Path) {
    let schema = Arc::new(
        parse_message_type(
            "message ds {
                required group image {
                    optional binary bytes;
                    optional binary path (UTF8);
                }
                optional binary title (UTF8);
                optional binary caption (UTF8);
            }",
        )
        .unwrap(),
    );
    let file = std::fs::File::create(path).unwrap();
    let mut w = SerializedFileWriter::new(file, schema, Arc::new(WriterProperties::builder().build())).unwrap();
    let groups: Vec<Vec<(Option<Vec<u8>>, &str, &str)>> = vec![
        vec![(Some(png(10)), "first", "a red one"), (None, "empty", "no picture")],
        vec![(Some(png(11)), "third", "a blue one")],
    ];
    for rows in groups {
        let mut g = w.next_row_group().unwrap();
        let mut col = 0;
        while let Some(mut c) = g.next_column().unwrap() {
            let (values, defs): (Vec<ByteArray>, Vec<i16>) = match col {
                0 => {
                    let defs = rows.iter().map(|r| if r.0.is_some() { 1 } else { 0 }).collect();
                    (rows.iter().filter_map(|r| r.0.clone().map(ByteArray::from)).collect(), defs)
                }
                1 => (Vec::new(), vec![0; rows.len()]),
                2 => (rows.iter().map(|r| ByteArray::from(r.1)).collect(), vec![1; rows.len()]),
                _ => (rows.iter().map(|r| ByteArray::from(r.2)).collect(), vec![1; rows.len()]),
            };
            c.typed::<ByteArrayType>().write_batch(&values, Some(&defs), None).unwrap();
            c.close().unwrap();
            col += 1;
        }
        g.close().unwrap();
    }
    w.close().unwrap();
}

#[test]
fn parquet_rows_come_through_with_their_text_and_a_row_without_a_picture_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("shard-0.parquet");
    write_parquet(&file);
    let source = source_of(dir.path()).unwrap();
    assert_eq!(source, Source::Parquet(vec![file.clone()]));

    let columns = Columns { description: "caption".into(), ..Columns::default() };
    let mut got = Vec::new();
    let mut skipped = Vec::new();
    each_picture(&source, &columns, false, |p| {
        got.push((p.label.clone(), p.title.clone(), p.description.clone(), p.bytes.len()));
        Ok(true)
    }, |label, why| skipped.push(format!("{label}: {why}")))
    .unwrap();
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(got[0].1.as_deref(), Some("first"));
    assert_eq!(got[0].2.as_deref(), Some("a red one"));
    assert!(got[0].0.ends_with("shard-0.parquet#0"));
    assert!(got[1].0.ends_with("#2"), "rows are numbered across row groups: {}", got[1].0);
    assert_eq!(skipped.len(), 1);
    assert!(skipped[0].contains("#1") && skipped[0].contains("no picture"), "{skipped:?}");

    // Shuffled, the same rows; stopping early stops.
    let mut n = 0;
    each_picture(&source, &columns, true, |_| { n += 1; Ok(n < 1) }, |_, _| {}).unwrap();
    assert_eq!(n, 1);

    let wrong = Columns { image: "img".into(), ..Columns::default() };
    let err = each_picture(&source, &wrong, false, |_| Ok(true), |_, _| {}).unwrap_err();
    assert!(err.to_string().contains("no column named img"), "{err}");
}

#[test]
fn a_folder_of_pictures_is_walked_in_name_order_and_hidden_files_are_left_out() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("day2")).unwrap();
    std::fs::write(dir.path().join("b.png"), png(1)).unwrap();
    std::fs::write(dir.path().join("a.JPG"), jpeg(2)).unwrap();
    std::fs::write(dir.path().join("day2/c.webp"), b"not really").unwrap();
    std::fs::write(dir.path().join("notes.txt"), b"x").unwrap();
    std::fs::write(dir.path().join(".hidden.png"), png(3)).unwrap();
    let Source::Files(files) = source_of(dir.path()).unwrap() else { panic!("not a folder of files") };
    let names: Vec<String> = files.iter().map(|p| p.strip_prefix(dir.path()).unwrap().display().to_string()).collect();
    assert_eq!(names, vec!["a.JPG", "b.png", "day2/c.webp"]);
    assert!(source_of(&dir.path().join("notes.txt")).is_err());
}

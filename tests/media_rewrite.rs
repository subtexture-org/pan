//! Two stages finishing one image at the same moment both rewrite its file.
//! Every rewrite must succeed, and the file must come out whole.

use pan::Pan;

fn make_png(w: u32, h: u32) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().unwrap();
        let px: Vec<u8> = (0..w * h * 3).map(|i| (i as u8).wrapping_mul(31)).collect();
        writer.write_image_data(&px).unwrap();
        writer.finish().unwrap();
    }
    out
}

#[test]
fn rewrites_of_one_image_at_once_all_land_and_leave_it_whole() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("pan.yml"), "storage_id: test-store\nindex_id: test-idx\n").unwrap();
    let store = Pan::open(dir.path()).unwrap();
    let img = store.put(&make_png(256, 256), Some("image/png")).unwrap();

    std::thread::scope(|s| {
        let handles: Vec<_> = (0..8)
            .map(|_| s.spawn(|| (0..10).map(|_| store.restamp(&img.id)).collect::<Vec<_>>()))
            .collect();
        for h in handles {
            for r in h.join().unwrap() {
                r.expect("every rewrite lands");
            }
        }
    });

    let abs = store.layout.abs(&img.media_path);
    let bytes = std::fs::read(&abs).unwrap();
    let decoder = png::Decoder::new(std::io::Cursor::new(&bytes));
    let mut reader = decoder.read_info().expect("a whole PNG");
    let mut buf = vec![0; reader.output_buffer_size()];
    reader.next_frame(&mut buf).expect("every pixel reads");
    let leftovers: Vec<_> = std::fs::read_dir(abs.parent().unwrap())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".partial"))
        .collect();
    assert!(leftovers.is_empty(), "no .partial left behind: {leftovers:?}");
}

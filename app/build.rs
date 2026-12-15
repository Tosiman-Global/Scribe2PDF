use std::fs;
use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=dist/index.html");

    let dist_dir = Path::new("dist");
    if fs::create_dir_all(dist_dir).is_ok() {
        let fav_path = dist_dir.join("favicon.ico");
        if !fav_path.exists() {
            // Minimal valid 1x1 32-bit BMP ICO (70 bytes)
            let ico: [u8; 70] = [
                0x00, 0x00, 0x01, 0x00, 0x01, 0x00, // ICONDIR: type=1, count=1
                0x01, 0x01, 0x00, 0x00, 0x01, 0x00, 0x20, 0x00, // 1x1, 1 plane, 32bpp
                0x30, 0x00, 0x00, 0x00, // bytes in res = 48
                0x16, 0x00, 0x00, 0x00, // offset = 22
                // BITMAPINFOHEADER (40 bytes)
                0x28, 0x00, 0x00, 0x00, // biSize = 40
                0x01, 0x00, 0x00, 0x00, // width = 1
                0x02, 0x00, 0x00, 0x00, // height = 2 (XOR + AND)
                0x01, 0x00, 0x20, 0x00, // planes=1, bitCount=32
                0x00, 0x00, 0x00, 0x00, // compression=0
                0x08, 0x00, 0x00, 0x00, // sizeImage=8
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                // XOR pixel (BGRA: emerald #1a664c) + AND mask (4 bytes)
                0x4c, 0x66, 0x1a, 0xff,
                0x00, 0x00, 0x00, 0x00,
            ];
            let _ = fs::write(fav_path, ico);
        }
    }
}

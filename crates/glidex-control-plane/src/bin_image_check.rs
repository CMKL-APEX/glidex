//! `glidex-image-check <dir>`: the confined check of a downloaded image
//! (spec/36-image-service.md I5, §6). Run as the oneshot unit
//! `glidex-image-check@<image id>.service`, which binds the image's work
//! directory at `/work`; it reads `request.json` there, runs `qemu-img`
//! on `in`, converts a raw image into `out.qcow2`, and writes
//! `result.json`. Exits non-zero only when it can't write an answer.

fn main() {
    let mut args = std::env::args_os().skip(1);
    let (Some(dir), None) = (args.next(), args.next()) else {
        eprintln!("usage: glidex-image-check <work directory>");
        std::process::exit(2);
    };
    if let Err(e) = glidex_control_plane::images::check::main_in(std::path::Path::new(&dir)) {
        eprintln!("glidex-image-check: {}", e);
        std::process::exit(1);
    }
}

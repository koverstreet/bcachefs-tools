// SPDX-License-Identifier: GPL-2.0
// bindgen-cli, as its own main() is: the CLI is the library's.

fn main() {
    let (builder, output, _verbose) = bindgen::builder_from_flags(std::env::args())
        .unwrap_or_else(|e| {
            eprintln!("bindgen: {e}");
            std::process::exit(1)
        });
    let bindings = builder.generate().unwrap_or_else(|e| {
        eprintln!("bindgen: {e}");
        std::process::exit(1)
    });
    if let Err(e) = bindings.write(output) {
        eprintln!("bindgen: writing the bindings: {e}");
        std::process::exit(1)
    }
}

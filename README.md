# HPMA Translator

A Windows 11 x64 desktop tool for investigating Harry Potter: Magic Awakened localization. No APK is included.

## Download
Open the [Actions tab](https://github.com/ludwici/HPMA-Translator/actions), select the latest successful **Windows EXE** run and download the **HPMA-Translator-Windows-x64** artifact. Extract HPMA-Translator.exe and run it. No Python, Rust, or Node.js installation is required to use the executable.

Select an APK anywhere on disk. The app inventories its ZIP entries without full extraction, probes NXPK headers and Cyrillic font coverage, and lets you save the report or extract selected research resources to a new folder. The original APK is opened read-only. The localization probe reads NXPK indexes, searches candidate English DBX table IDs using several unverified hash hypotheses, and exports raw matches and index dumps. NXPK payload decoding, translation and APK patching are not implemented yet.

## Development
Run `cargo test` and `cargo run --release` on Windows. CI targets x86_64-pc-windows-msvc. Build artifacts are retained for 7 days. Builds are unsigned.

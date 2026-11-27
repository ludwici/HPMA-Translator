# HPMA Translator

A Windows 11 x64 desktop tool for investigating Harry Potter: Magic Awakened localization. No APK is included.

## Download
Open the [Actions tab](https://github.com/ludwici/HPMA-Translator/actions), select the latest successful **Windows EXE** run and download the **HPMA-Translator-Windows-x64** artifact. Extract HPMA-Translator.exe and run it. No Python, Rust, or Node.js installation is required to use the executable.

Select an APK anywhere on disk. The app inventories its ZIP entries without full extraction, probes NXPK headers and Cyrillic font coverage, and lets you save the report or extract selected research resources to a new folder. The original APK is opened read-only. The localization probe reads NXPK indexes, searches candidate English DBX table IDs using several unverified hash hypotheses, and exports raw matches and index dumps. The **Export texts EN** button decodes the English DBXHZ/DBXZ tables in the tested HPMA global layout and writes three UTF-8 JSON dictionaries with original keys, English text, metadata and empty Russian translation fields. The experimental **Build test APK** button imports sparse or full JSON translation files (only nonempty text_ru), checks original text and metadata and common formatting tokens, rebuilds DBX and NXPK resources, and verifies the resulting ZIP by extracting the English tables again. It produces an unsigned APK in a new folder; standard Android zip alignment and signing with your own key are required before installation. Original signatures cannot be retained. No device compatibility or server acceptance is claimed. Research reference for the outer NXPK layout and mode-1 transform: [NeoXResearch](https://github.com/ZhangFengze/NeoXResearch), [neox_tools](https://github.com/ReturnToFirst/neox_tools). No original game assets are committed.

## Development
Run `cargo test` and `cargo run --release` on Windows. CI targets x86_64-pc-windows-msvc. Build artifacts are retained for 7 days. Builds are unsigned.

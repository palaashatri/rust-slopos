# SLOPOS-I

![A SLOPOS-I session: the menu bar at the top, Calculator in the middle, and the Dock at the bottom](docs/screenshots/session-dock-calculator.png)

![Files with the Places sidebar](docs/screenshots/p1/files.png)
![Control Panels on the Desktop page](docs/screenshots/p1/control-panels-desktop.png)
![Software listing a signed catalogue](docs/screenshots/p1/software.png)
![The amd64 live ISO desktop in QEMU](docs/screenshots/p1/iso-amd64-desktop.png)

## Build / Run / Install

From source:

```bash
git clone https://github.com/palaashatri/rust-slopos.git
cd rust-slopos
sudo ./install.sh --distro ubuntu   # or --distro arch
```

Installing changes system files, so use a disposable VM while SLOPOS is alpha. Building and running the tests is safe anywhere:

```bash
cargo build --workspace --locked
cargo test --workspace --locked
```

See [docs/development.md](docs/development.md) for prerequisites, running a session from the source tree and the QA scripts.

## License

MIT. See [LICENSE](LICENSE). Third-party software and assets keep their own licenses; see [THIRD_PARTY_LICENSES.txt](THIRD_PARTY_LICENSES.txt).

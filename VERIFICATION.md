# NetPulse 1.1.0 verification

[<kbd>Русский</kbd>](docs/ru/VERIFICATION.md)

[Machine-readable report](VERIFICATION.json) · [Release notes](RELEASE_NOTES.md)

- 65 QML results passed. The packaged UI opened nine sections with software rendering and zero QML errors. The portable client started and retained its profile after its folder was moved.
- The unchanged backend passed 206 Rust tests and 18 IPC checks. An earlier candidate preserved an isolated 1.0.10 profile and subscription through an installer upgrade with a simulated Windows service.
- Live TUN/WFP traffic and recovery, migration of a working Windows TUN service, and launch on a clean Windows host remain unverified.

The report records the SHA-256 of the installer and portable archive.

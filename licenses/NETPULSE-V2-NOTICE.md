# NetPulse 1.1.0 licensing and source code

NetPulse is a Windows client with a Qt Quick interface and a Rust controller and TUN service. Its source is licensed under GPL-3.0-or-later. The distribution includes the license in `LICENSE.txt`. The corresponding `NetPulse-Source.zip` includes the application source, the Rust lockfile and the build scripts. [NetPulse repository](https://github.com/HACKYASHER/NetPulse)

The installer and portable ZIP bundle the official Windows builds of sing-box 1.14.7 and Xray-core 26.11.9, with the `libcronet.dll` supplied by the sing-box release. sing-box retains its upstream GPL terms and additional notices. Xray-core is licensed under MPL-2.0. The distribution keeps the original licenses in `cores/licenses`. The corresponding `NetPulse-Engine-Sources.zip` contains tagged engine sources, dependency sources and a checksum manifest. [sing-box v1.14.7](https://github.com/SagerNet/sing-box/releases/tag/v1.14.7) · [Xray-core v26.11.9](https://github.com/XTLS/Xray-core/releases/tag/v26.11.9)

NetPulse links dynamically to Qt 6.8.3. The applicable GPLv3 and LGPLv3 texts, module notices, source locations and SDK manifests are in `licenses/qt`. The Rust dependency inventory is in `licenses/backend-current.json`, with original notices in `licenses/retained-backend`. [Qt open-source licensing](https://www.qt.io/development/open-source-lgpl-obligations)

Country flags use flag-icons 7.5.0 under the MIT license. English and Russian territory names use Unicode CLDR 48.0.0 under the Unicode License v3. The corresponding terms are in `licenses/flag-icons.txt` and `licenses/unicode-cldr.txt`. [Full component inventory](../THIRD-PARTY.md)

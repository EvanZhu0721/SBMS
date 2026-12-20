# SBMS notices

[![Made with Slint](https://raw.githubusercontent.com/slint-ui/slint/v1.17.1/logo/MadeWithSlint-logo-whitebg.png)](https://slint.dev/)

Copyright (c) 2026 EvanZhu0721 and SBMS contributors.

The Rust host and other original SBMS files are distributed under the
MIT + NO CLAUDE License (MITNC-1.0). See the repository's LICENSE file
or licenses/MITNC-1.0.txt in the installed application.
Copies previously released under GPL-3.0-only retain that license.
Third-party components retain their own terms as described below.

SBMS means "SBMS bridges multiple screens".

`driver/Driver.cpp` is a substantially reduced derivative of Microsoft's
Indirect Display Driver sample:

https://github.com/microsoft/Windows-driver-samples/tree/main/video/IndirectDisplay

That derived driver source remains subject to the Microsoft Public License.
The complete license is included at `LICENSES/MS-PL.txt`.

The Material icon paths in `ui/controls.slint` and `ui/pages/main.slint` are adapted from
Google Material Design Icons for use in Slint:

https://github.com/google/material-design-icons

Those icon paths retain the Apache License, version 2.0. The complete license is
included at `LICENSES/Apache-2.0.txt` and installed as `licenses/Apache-2.0.txt`.

The high-quality sampling shaders in `src/sampling_quality.hlsl` and
`src/sampling_ewa_lut.hlsl` adapt libplacebo's EWA LanczosSharp filter construction
and antiringing, with SBMS-specific source defringing and scaling passes:

https://github.com/haasn/libplacebo/tree/285d1cc8af2ab79b72ac662eb09736de8c12392b

The adapted portions retain libplacebo's LGPL-2.1-or-later license and source
notices in their source headers. The complete license is included at
`LICENSES/LGPL-2.1.txt` and installed as `licenses/LGPL-2.1.txt`.

The Material widget subset in `ui/vendor` is adapted from Slint 1.17.1:

https://github.com/slint-ui/slint/tree/v1.17.1/internal/compiler/widgets

Copyright © SixtyFPS GmbH <info@slint.dev>. SBMS uses Slint and these
widgets under the Slint Royalty-free Desktop, Mobile, and Web Applications
License 2.0. See LICENSES/Slint-Royalty-free-2.0.md in the repository or
licenses/Slint-Royalty-free-2.0.md in the installed application.
The original notices and upstream licensing alternatives remain in the files.
Redistributors must comply with Slint's attribution requirements.

The native output routing compatibility layer uses the minhook Rust wrapper
and MinHook, including its HDE disassembler. Their MIT and BSD-style notices
are preserved in `LICENSES/MinHook.txt`, installed as `licenses/MinHook.txt`.

Repository builds are development builds. A distributable Windows driver still
requires an appropriate signing and certification process.

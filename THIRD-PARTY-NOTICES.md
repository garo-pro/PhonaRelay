# Third-party notices

The source code of PhonaRelay is licensed under the MIT license (see `LICENSE`).

**The client packages as a whole are distributed under the GNU General Public License, version 3**, because they contain Piper and espeak-ng, which are licensed under it. The license text is in `licenses/GPL-3.0.txt` of every client package. The complete source of a package is this repository at the commit the package was built from, together with the Piper and espeak-ng versions named in `engine/CMakeLists.txt`. The server contains neither of them.

## Piper (libpiper, client)

Copyright (c) the Piper contributors and the Open Home Foundation. GPL-3.0. https://github.com/OHF-Voice/piper1-gpl

`engine/cmake/patch_piper.cmake` lists the changes made to it.

## espeak-ng (client, statically linked, with its pronunciation data)

Copyright (c) 1995-2014 Jonathan Duddington, (c) 2015-2026 Reece H. Dunn and contributors. GPL-3.0 or later. https://github.com/espeak-ng/espeak-ng

## ONNX Runtime (client)

Copyright (c) Microsoft Corporation. MIT license. https://github.com/microsoft/onnxruntime

Its license and the notices of its own components are in `licenses/onnxruntime-LICENSE.txt` and `licenses/onnxruntime-ThirdPartyNotices.txt`. DirectML itself is part of Windows and not included.

## LAME (statically linked into the server)

Copyright (c) 1999-2026 The LAME Project. LGPL-2.0 or later. https://lame.sourceforge.io

Used through mp3lame-encoder and mp3lame-sys (LGPL-3.0), https://github.com/DoumanAsh/mp3lame-sys. To use a changed version, point Cargo at it with a `[patch.crates-io]` entry and rebuild the server.

## libopus (statically linked into the server)

Copyright (c) 2001-2023 Xiph.Org, Skype Limited, Octasic, Jean-Marc Valin, Timothy B. Terriberry, CSIRO, Gregory Maxwell, Mark Borgerding, Erik de Castro Lopo, Mozilla, Amazon. BSD 3-clause license. https://opus-codec.org/license/

opusic-sys: BSD 3-clause. https://github.com/DoumanAsh/opusic-sys

## wxWidgets (statically linked into the client through wxDragon)

wxWindows Library Licence, Version 3.1 (LGPL with an exception that permits distribution of binaries linked with wxWidgets under the licensee's own terms). https://www.wxwidgets.org/about/licence/

wxDragon: MIT or Apache-2.0. https://github.com/AllenDang/wxDragon

## Microsoft Visual C++ runtime (Windows client only)

`msvcp140.dll`, `msvcp140_1.dll`, `vcruntime140.dll` and `vcruntime140_1.dll` are distributed under the Microsoft Visual Studio redistribution terms.

## Piper voices

Voices are not bundled. The server downloads them from https://huggingface.co/rhasspy/piper-voices. **Every voice has its own license**, depending on the recordings it was trained with; some exclude commercial use. The server keeps the `MODEL_CARD` that names it next to each voice.

## Rust crates

The client and server are built from many Rust crates under MIT, Apache-2.0 and similar permissive licenses. `cargo tree` lists them; `cargo about` can generate a full report.

## Design credit

PhonaRelay is derived from VerbaRelay, its counterpart for speech recognition (MIT), https://github.com/garo-pro/VerbaRelay.

The updater design (semantic versions for stable releases, commit hashes for development builds, minisign verification) is inspired by ship-shape by trypsynth (MIT), https://github.com/trypsynth/ship-shape. No code was copied.

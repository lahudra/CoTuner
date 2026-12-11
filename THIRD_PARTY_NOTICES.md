# Third-party components

CoTuner's own source code is MIT-licensed (see `LICENSE`). The components below are
bundled unmodified and remain under their authors' terms.

## PawnIO modules (`modules/RyzenSMU.bin`, `modules/AMDFamily17.bin`, `modules/SmbusPIIX4.bin`)
By namazso and contributors, https://github.com/namazso/PawnIO.Modules
License: GNU LGPL 2.1, full text in `modules/COPYING`. SmbusPIIX4.bin is from the official release 0.2.12, unmodified. The PawnIO driver itself is not
bundled; users install it separately (`winget install namazso.PawnIO`).

## PawnIO installer 2.2.0 (`third_party/pawnio/PawnIO_setup.exe`)
By namazso, https://github.com/namazso/PawnIO (official release from
https://github.com/namazso/PawnIO.Setup), Authenticode-signed by its author, unmodified.
The PawnIO driver is licensed under the GNU GPL 2.0 or later; its complete source code is
available at https://github.com/namazso/PawnIO. CoTuner only runs the installer
(`-install -silent`) when the driver is missing and the user agrees.

## y-cruncher v0.8.7.9547b (`third_party/y-cruncher/y-cruncher.7z`)
By Alexander J. Yee, http://www.numberworld.org/y-cruncher/
Bundled: the Zen 4 (22-ZN4), Zen 5 (24-ZN5) and AVX2 (19-ZN2) builds with their runtime
DLLs and the original `Read Me.txt` / `Libraries.txt`.
From the author's readme: "You may mirror and distribute this software free of charge for
any purpose. You may use this software free of charge for any non-commercial purpose."
The third-party libraries it uses are listed in `Libraries.txt` inside the archive.

## Prime95 v30.19 build 20 (`third_party/prime95/prime95.7z`)
By George Woltman / Mersenne Research, Inc. (GIMPS), https://www.mersenne.org/
Bundled: the official Windows 64-bit build, unmodified, with its `license.txt`
(also at `third_party/prime95/LICENSE-prime95.txt`). Full terms: https://www.mersenne.org/legal/
Prime95 is included for convenience as a stress test only; it is not used for GIMPS work
(PrimeNet is disabled). If the copyright holder objects to its inclusion, it will be removed
and downloaded from mersenne.org at first use instead.

### Fixed

- The Linux native libraries the release ships — `librelate_ffi.so` in
  `@relate/relate-linux-x64`/`@relate/relate-linux-arm64`, and the same
  bytes in the Java natives and the NuGet package — and the
  `relate-linux-arm64` binary required glibc 2.39, above the documented
  2.35 floor, so the Node client and the arm64 CLI refused to load on
  Debian 12 and Ubuntu 22.04. Every Linux artifact now builds in the
  pinned baseline container and the release fails if any shipped
  glibc-linked Linux artifact exceeds the floor (#1138).

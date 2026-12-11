### Fixed

- The Linux CLI, the arm64 CLI and the Linux FFI library now run on glibc 2.34 systems such as Amazon Linux 2023 and RHEL 9: the geographic point distance no longer binds `hypot@GLIBC_2.35`, and the documented and release-gated glibc floor is 2.34 (GH #1812).

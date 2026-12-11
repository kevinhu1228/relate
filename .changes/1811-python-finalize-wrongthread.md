### Fixed

- Python: a connection opened on a worker thread and still referenced when the interpreter exits no longer prints a Rust panic and an "Exception ignored in `Connection.__del__`" traceback during finalization; it is released silently (GH #1803).

# Changes to Lepton (lepton_jpeg 0.5.9, commit ce9584042c4c23abd40e71af21f74992458b29d2)

Source: https://github.com/microsoft/lepton_jpeg_rust, Apache-2.0 (LICENSE.txt, NOTICE.txt unchanged). Only `lib/` is
copied. Files changed, as section 4(b) of the licence asks:

* `Cargo.toml`: stands alone; `git-version`, `cpu-time`, `thread-priority` and the test dependencies removed.
* `src/structs/lepton_file_writer.rs`: the revision written into each file is fixed to the upstream commit (the build
  would otherwise take the commit of whatever repository holds this copy).
* `src/metrics.rs`: CPU time measured with the wall clock.
* `src/structs/simple_threadpool.rs`: no thread priorities.
* `src/structs/lepton_header.rs`: overlapping partition row ranges are an error (memory bound).

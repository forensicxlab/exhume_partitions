# Exhume Partitions

In 0.6, use `Partitions::inspect` for bounded, fallible MBR/GPT/EBR discovery.
The permissive `Partitions::new` and recursive `ebr::parse_ebr` entry points have
been removed. Malformed or truncated layouts return an error rather than a
successful empty or incomplete inventory. GPT-only consumers can continue to
use `discover_gpt`; `inspect_gpt` supplies the separate forensic issue report.

The Exhume Partitions documentation is maintained at [forensicxlab.com](https://www.forensicxlab.com/docs/exhume_partitions/getting-started).

### Fixed

- Markdown vaults no longer wedge on prose filenames: key-property
  inference never offers a label's body properties (and both load and
  checkpoint refuse a body property resolved as key), and over-long
  stems or folder paths refuse at plan time naming the node and the
  key-pin remedy instead of failing mid-apply with `ENAMETOOLONG`
  (ADR-0875).
- Markdown stores refuse label-less writes at commit through the folder
  commit gate — a bare `CREATE (n)`, a bare variable in a `CREATE`
  pattern, or removing a node's last label — so failed statements,
  transactions, and batches never leave unlabeled ghost nodes behind to
  poison subsequent checkpoints (ADR-0875).

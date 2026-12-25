### Changed

- RANGE indexes use about half the memory per indexed node for unique-valued
  properties (501 to 261 bytes in a 1M-node measurement); query results and
  ordering are unchanged. Reported in #2632.

### Fixed

- `toInteger()` of a digit string in non-ASCII digits now converts like
  Neo4j: the digits are read the way the JDK reads them, so fullwidth
  `toInteger('１２٣')`, Arabic-Indic `toInteger('١٢٣')` and mixed-script
  runs answer the integer their digit values spell (`123`), in the
  exact-decimal step too (`toInteger('１２.５')` = 12, `toInteger('1e２')`
  = 100), and leading zeros still parse. Signs stay ASCII and a non-digit
  in any script (`'１x'`) is still null; `toFloat()` is unchanged.

### Fixed

- Slicing a STRING with a range subscript is now a compile-time type error
  wherever the operand type is statically known (`'abc'[1..]` → error
  `InvalidArgumentType: subscript requires a list or map`), matching the
  reference server's list requirement; list slicing, the single-index form,
  and values whose type is only known per row are unchanged.

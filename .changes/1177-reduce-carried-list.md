### Fixed

- A large list carried unchanged in a `reduce` state is no longer re-walked on every step: the depth check measures it once per reduce, so `reduce(st = [big, 0], i IN range(1, 10000) | [st[0], st[1] + 1])` over a 100k-element list drops from 3.3 s to 20 ms and a 1M-element list stays near its own size instead of growing with the step count.

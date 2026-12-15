# B+ tree

Keys and values live in leaf pages; interior pages only hold separator
keys and child pointers. Leaves are linked so range scans walk sideways
without going back up the tree.

## Splits and merges

Pages split by byte size, not by entry count, because keys and values
have different lengths. A page that drops below a quarter full borrows
from a sibling or merges with it. The root page id never changes: when
the root splits, its contents move to two new children.

## Limits

Keys are at most 256 bytes and values at most 1024 bytes, so at least
three entries always fit in one 4 KiB page.

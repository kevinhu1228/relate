### Notes

- The adr-numbers CI check now enforces the accepted-before-merge
  gate: an implementation change may co-land or title-cite an ADR only
  when it is already accepted or superseded; prose-only changes keep
  landing proposed ADRs ahead of their implementation

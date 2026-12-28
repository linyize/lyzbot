# Instructions

Implement the two functions in `/app/parseints.go` (package `parseints`):

- `Sum(nums []int) int` — return the sum of all numbers in `nums`; return 0 for a `nil` or empty slice.
- `ParseInts(s string) ([]int, error)` — parse a comma-separated list of integers. Surrounding whitespace around each item is ignored. An empty (or all-whitespace) input returns an empty slice and a `nil` error. Any item that is not a valid base-10 integer (e.g. `"x"`, `"1.5"`) must produce a non-nil error.

Keep the function names and signatures exactly as given.

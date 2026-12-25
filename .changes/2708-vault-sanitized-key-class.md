### Notes

- The markdown vault codec's tests now round-trip a key value for every spelling the filename sanitizer changes (a replaced character, a value of only replaced characters, trimmed or prefixed forms), so a load that replaces the value with its filename stem reads red.

#!/usr/bin/env python3
"""Tests for scripts/mutation_lane.py (ADR-1014): a missed mutant that is not
on the shrink-only list is red, a listed mutant that is now caught is red (the
list cannot go stale), timeouts and unviable mutants never gate, and the list
itself names real files of the lane's targets."""

import collections
import os
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from script_loader import ROOT, load

lane = load("mutation_lane", ROOT / "scripts" / "mutation_lane.py")

WAL = "relate/relate-storage/src/wal.rs"
OPEN = "relate/relate-storage/src/wal/open.rs"
SAFE = "relate/relate-front/src/validate/safe_mode.rs"
TARGET = lane.TARGETS["wal"]


def listed(*keys):
    return collections.Counter(keys)


def outcomes(missed=(), caught=(), timeout=(), unviable=()):
    out = Path(tempfile.mkdtemp())
    for name, lines in (("missed", missed), ("caught", caught), ("timeout", timeout), ("unviable", unviable)):
        (out / f"{name}.txt").write_text("".join(f"{l}\n" for l in lines))
    return out


class MergedShards(unittest.TestCase):
    def test_one_key_split_across_two_shards_is_judged_on_the_merged_outcomes(self):
        # `a` names two sites: missed in shard A, caught in shard B; listed once.
        listed_a = listed(f"{WAL} :: a")
        shard_a = outcomes(missed=[f"{WAL}:1:1: a"])
        shard_b = outcomes(caught=[f"{WAL}:9:1: a"])
        self.assertTrue(lane.judge(listed_a, [shard_b], TARGET).stale, "alone, shard B would read it as stale")
        merged = lane.judge(listed_a, [shard_a, shard_b], TARGET)
        self.assertFalse(merged.red, merged)

    def test_the_real_scan_seg_key_that_two_wal_shards_split(self):
        # From the full CI run of 2026-12-25 (run 51740672732): wal/scan.rs has
        # `replace || with && in scan_seg` at two sites; line 432 was missed in one
        # shard and line 475 caught in another. Listed once. Judged per shard, the
        # second shard read the entry as stale (a false red); merged, it is green.
        scan = "relate/relate-storage/src/wal/scan.rs"
        entry = f"{scan} :: replace || with && in scan_seg"
        missed_shard = outcomes(missed=[f"{scan}:432:43: replace || with && in scan_seg"])
        caught_shard = outcomes(caught=[f"{scan}:475:51: replace || with && in scan_seg"])
        self.assertEqual(lane.judge(listed(entry), [caught_shard], TARGET).stale, [entry])
        self.assertFalse(lane.judge(listed(entry), [missed_shard, caught_shard], TARGET).red)

    def test_a_listed_site_caught_in_the_other_shard_is_still_stale_when_merged(self):
        listed_a = listed(f"{WAL} :: a", f"{WAL} :: a")
        v = lane.judge(listed_a, [outcomes(missed=[f"{WAL}:1:1: a"]), outcomes(caught=[f"{WAL}:9:1: a"])], TARGET)
        self.assertEqual(v.stale, [f"{WAL} :: a"])


class Complete(unittest.TestCase):
    def shard_out(self, marker):
        out = outcomes()
        if marker:
            (out / lane.SHARD_FILE).write_text(marker + "\n")
        return out

    def test_every_shard_present_is_complete(self):
        outs = [self.shard_out("0/3"), self.shard_out("1/3"), self.shard_out("2/3")]
        self.assertIsNone(lane.missing_shards(outs))

    def test_a_shard_that_never_arrived_is_named(self):
        outs = [self.shard_out("0/3"), self.shard_out("2/3")]
        self.assertIn("missing [1]", lane.missing_shards(outs))

    def test_shards_of_different_runs_are_refused(self):
        self.assertIn("disagree", lane.missing_shards([self.shard_out("0/2"), self.shard_out("1/3")]))

    def test_an_outcome_set_without_a_shard_marker_is_refused(self):
        self.assertIn("carries no", lane.missing_shards([self.shard_out(None)]))


class Normalize(unittest.TestCase):
    def test_line_and_column_are_stripped(self):
        self.assertEqual(
            lane.normalize(f"{WAL}:163:12: replace > with >= in check_payload_cap"),
            f"{WAL} :: replace > with >= in check_payload_cap",
        )

    def test_a_listed_form_is_kept_and_comments_are_skipped(self):
        self.assertEqual(lane.normalize(f"{WAL} :: delete !"), f"{WAL} :: delete !")
        self.assertIsNone(lane.normalize("# a comment"))
        self.assertIsNone(lane.normalize("   "))

    def test_a_line_that_is_neither_form_is_an_error(self):
        with self.assertRaises(ValueError):
            lane.normalize("garbage")

    def test_a_mutation_containing_a_location_like_text_keeps_its_tail(self):
        self.assertEqual(
            lane.normalize(f"{WAL}:1:2: replace foo with a:3:4: b"), f"{WAL} :: replace foo with a:3:4: b"
        )


class Judge(unittest.TestCase):
    def judge(self, listed_keys, **kw):
        return lane.judge(listed(*listed_keys), [outcomes(**kw)], TARGET)

    def test_every_listed_mutant_still_missed_is_green(self):
        v = self.judge([f"{WAL} :: a", f"{WAL} :: b"], missed=[f"{WAL}:1:1: a", f"{WAL}:2:1: b"])
        self.assertFalse(v.red)

    def test_a_new_missed_mutant_is_red_and_named(self):
        v = self.judge([f"{WAL} :: a"], missed=[f"{WAL}:1:1: a", f"{WAL}:9:1: brand new"])
        self.assertTrue(v.red)
        self.assertEqual(v.new_misses, [f"{WAL} :: brand new"])
        self.assertIn("brand new", lane.report("wal", v))
        self.assertIn("Escalate when", lane.report("wal", v))

    def test_a_listed_mutant_now_caught_is_red_and_asks_for_the_deletion(self):
        v = self.judge([f"{WAL} :: a", f"{WAL} :: b"], missed=[f"{WAL}:1:1: a"], caught=[f"{WAL}:2:1: b"])
        self.assertTrue(v.red)
        self.assertEqual(v.stale, [f"{WAL} :: b"])
        self.assertIn("delete these lines", lane.report("wal", v))

    def test_a_listed_mutant_that_timed_out_or_did_not_build_is_neither_red_nor_stale(self):
        v = self.judge(
            [f"{WAL} :: a", f"{WAL} :: b"], timeout=[f"{WAL}:1:1: a"], unviable=[f"{WAL}:2:1: b"]
        )
        self.assertFalse(v.red)
        self.assertEqual((v.timeouts, v.unviable, v.untouched), (1, 1, 2))

    def test_a_key_at_three_sites_caught_twice_and_timed_out_once_leaves_the_list(self):
        # The real `64 * 1024 * 1024` / `256 * 1024` constants in wal.rs: the same
        # `replace * with +` at three sites, two caught and one timed out on Linux
        # (a timeout is neither missed nor caught). Nothing is missed, so a line
        # for the key is stale (red) and no line at all is green.
        key = f"{WAL} :: replace * with +"
        run = dict(
            caught=[f"{WAL}:24:38: replace * with +", f"{WAL}:29:53: replace * with +"],
            timeout=[f"{WAL}:24:45: replace * with +"],
        )
        kept = self.judge([key], **run)
        self.assertTrue(kept.red)
        self.assertEqual(kept.stale, [key])
        gone = self.judge([], **run)
        self.assertFalse(gone.red)
        self.assertEqual(gone.timeouts, 1)

    def test_a_listed_mutant_another_shard_ran_is_not_decided_here(self):
        v = self.judge([f"{WAL} :: a"])
        self.assertFalse(v.red)
        self.assertEqual(v.untouched, 1)

    def test_a_duplicate_is_a_count_not_a_set(self):
        two = [f"{WAL} :: dup", f"{WAL} :: dup"]
        self.assertFalse(self.judge(two, missed=[f"{WAL}:1:1: dup", f"{WAL}:2:1: dup"]).red)
        # a third site missed is a new miss
        v = self.judge(two, missed=[f"{WAL}:{i}:1: dup" for i in (1, 2, 3)])
        self.assertEqual(v.new_misses, [f"{WAL} :: dup"])
        # one of the two caught while one is still missed: one entry is stale
        v = self.judge(two, missed=[f"{WAL}:1:1: dup"], caught=[f"{WAL}:2:1: dup"])
        self.assertEqual(v.stale, [f"{WAL} :: dup"])

    def test_only_the_targets_files_are_judged(self):
        # a safe-mode miss is not this target's, and a safe-mode entry is not stale here
        v = self.judge([f"{SAFE} :: a"], missed=[f"{SAFE}:1:1: stranger"], caught=[f"{SAFE}:2:1: a"])
        self.assertFalse(v.red)
        # the wal/ submodules are the target's
        v = self.judge([], missed=[f"{OPEN}:3:3: new"])
        self.assertEqual(v.new_misses, [f"{OPEN} :: new"])


class Colour(unittest.TestCase):
    def test_a_coloured_mutation_line_normalizes_like_a_plain_one(self):
        plain = f"{WAL}:9:5: replace foo -> bool with true"
        coloured = f"{WAL}:9:5: replace \x1b[38;5;13mfoo\x1b[0m \x1b[35m-> bool\x1b[0m with \x1b[33mtrue\x1b[0m"
        self.assertEqual(lane.normalize(coloured), lane.normalize(plain))

    def test_both_cargo_mutants_commands_ask_for_no_colour(self):
        self.assertIn("never", lane.list_command("wal")[lane.list_command("wal").index("--colors") + 1])
        cmd = lane.mutants_command("wal", Path("o"), None, 2)
        self.assertEqual(cmd[cmd.index("--colors") + 1], "never")


class Vanished(unittest.TestCase):
    def test_a_listed_mutant_the_universe_no_longer_holds_is_named(self):
        listed_c = listed(f"{WAL} :: a", f"{WAL} :: gone")
        universe = lane.read_lines([f"{WAL}:1:1: a", f"{WAL}:2:1: other"])
        self.assertEqual(lane.vanished(listed_c, universe, TARGET), [f"{WAL} :: gone"])

    def test_a_duplicate_entry_needs_as_many_sites(self):
        listed_c = listed(f"{WAL} :: dup", f"{WAL} :: dup")
        one = lane.read_lines([f"{WAL}:1:1: dup"])
        self.assertEqual(lane.vanished(listed_c, one, TARGET), [f"{WAL} :: dup"])
        two = lane.read_lines([f"{WAL}:1:1: dup", f"{WAL}:2:1: dup"])
        self.assertEqual(lane.vanished(listed_c, two, TARGET), [])

    def test_entries_of_other_targets_are_not_checked_here(self):
        self.assertEqual(lane.vanished(listed(f"{SAFE} :: x"), collections.Counter(), TARGET), [])


class Command(unittest.TestCase):
    def test_the_command_is_the_pilots_with_nextest_and_the_module_filter(self):
        cmd = lane.mutants_command("wal", Path("o"), "2/6", 2)
        self.assertEqual(cmd[:2], ["cargo", "mutants"])
        for flag in ("--no-shuffle", "--test-tool", "nextest", "--shard", "2/6"):
            self.assertIn(flag, cmd)
        self.assertEqual(cmd[-4:], ["--", "--lib", "-E", "test(wal::)"])
        self.assertIn("relate/relate-storage/src/wal/*.rs", cmd)
        i = cmd.index("--minimum-test-timeout")
        self.assertEqual(cmd[i + 1], "120")

    def test_a_malformed_shard_is_a_usage_error(self):
        self.assertEqual(lane.run("wal", Path("o"), "two", 10, 1), 2)


class SharedTarget(unittest.TestCase):
    def test_more_than_one_job_over_a_set_target_dir_is_refused_with_the_reason_and_both_fixes(self):
        message = lane.shared_target_refusal(2, {"CARGO_TARGET_DIR": "/target"})
        self.assertIsNotNone(message)
        for part in ("share one build directory", "mis-attribute kills", "Unset CARGO_TARGET_DIR", "--jobs 1"):
            self.assertIn(part, message)
        self.assertIsNotNone(lane.shared_target_refusal(8, {"CARGO_TARGET_DIR": "/t"}))

    def test_one_job_or_no_target_dir_is_allowed(self):
        self.assertIsNone(lane.shared_target_refusal(1, {"CARGO_TARGET_DIR": "/target"}))
        self.assertIsNone(lane.shared_target_refusal(2, {}))
        self.assertIsNone(lane.shared_target_refusal(2, {"CARGO_TARGET_DIR": ""}))
        self.assertIsNone(lane.shared_target_refusal(1, {}))

    def test_run_exits_2_before_running_anything_when_refused(self):
        with mock.patch.dict(os.environ, {"CARGO_TARGET_DIR": "/target"}), mock.patch.object(
            lane.subprocess, "run"
        ) as run:
            self.assertEqual(lane.run("wal", Path("o"), None, 10, 2), 2)
            run.assert_not_called()


class TheList(unittest.TestCase):
    def test_every_entry_names_a_real_file_so_a_rename_cannot_strand_it(self):
        for key in lane.read_list(ROOT / lane.LIST):
            path = key.split(" :: ", 1)[0]
            self.assertTrue((ROOT / path).is_file(), f"{path}: the list names a file that does not exist")

    def test_every_entry_belongs_to_a_lane_target_or_is_a_carried_executor_one(self):
        # A target's part of the list may shrink to nothing: that is the goal.
        counts = lane.read_list(ROOT / lane.LIST)
        carried = {k for k in counts if not any(lane.in_target(k, t) for t in lane.TARGETS.values())}
        self.assertTrue(all(k.startswith("relate/relate-executor/") for k in carried), carried)


if __name__ == "__main__":
    unittest.main()

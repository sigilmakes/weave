from __future__ import annotations

import asyncio
import os
import sys
import unittest

SRC = os.path.join(os.path.dirname(__file__), "..", "src")
if SRC not in sys.path:
    sys.path.insert(0, SRC)

from rlm.history import HistoryNamespace  # noqa: E402


class FakeHost:
    """One recorded call per host round trip, and the answer the host would give."""

    def __init__(self, replies=None):
        self.replies = replies or {}
        self.calls = []

    async def __call__(self, kind, payload):
        self.calls.append((kind, payload))
        return self.replies.get(kind, {"ok": True})

    @property
    def writes(self):
        return [call for call in self.calls if call[0] == "history.edit"]


def history_namespace(replies=None):
    host = FakeHost(replies)
    return HistoryNamespace("session-a", transport=host), host


STATUS = {
    "ok": True,
    "used": 92151,
    "window": 300000,
    "estimate": 94000,
    "messages": 812,
    "largest": [{"selector": {"turn": 37}, "tokens": 41208, "preview": "tool \u00b7 frames"}],
}


class HistorySurfaceTest(unittest.TestCase):
    def test_status_returns_the_figures_the_host_reports(self):
        history, host = history_namespace({"history.status": STATUS})
        status = asyncio.run(history.status())
        self.assertEqual(status, STATUS)
        self.assertEqual(status["messages"], 812, "the count reaches the model unchanged")
        self.assertEqual(host.calls, [("history.status", {"session": "session-a"})])

    def test_one_selector_round_trips_unchanged(self):
        history, host = history_namespace({"history.read": {"ok": True, "turns": [], "tokens": 0, "truncated": False}})
        for selector in (
            {"turn": 12},
            {"turns": [12, 19]},
            {"turns": [12, None]},
            {"last": 3},
            {"label": "checkpoint"},
            {"entry": "add14d86"},
        ):
            asyncio.run(history.read(selector))
        self.assertEqual(
            [payload["selector"] for _, payload in host.calls],
            [
                {"turn": 12},
                {"turns": [12, 19]},
                {"turns": [12, None]},
                {"last": 3},
                {"label": "checkpoint"},
                {"entry": "add14d86"},
            ],
        )

    def test_a_read_answer_is_one_item_per_turn(self):
        read = {
            "ok": True,
            "turns": [
                {"selector": {"turn": 12}, "text": "one", "tokens": 41},
                {"selector": {"turn": 13}, "text": "two", "tokens": 88},
            ],
            "tokens": 129,
            "truncated": False,
        }
        history, _ = history_namespace({"history.read": read})
        result = asyncio.run(history.read({"turns": [12, 13]}))
        self.assertEqual([item["turns" if False else "selector"] for item in result["turns"]], [{"turn": 12}, {"turn": 13}])
        self.assertEqual(result["tokens"], 129)

    def test_a_record_read_fetches_one_recorded_row(self):
        read = {
            "ok": True,
            "entry": "add14d86",
            "text": "the pre-edit turn",
            "tokens": 42,
            "truncated": False,
        }
        history, host = history_namespace({"history.read": read})
        result = asyncio.run(history.read({"entry": "add14d86"}))
        self.assertIs(result, read)
        self.assertEqual(result["text"], "the pre-edit turn")
        self.assertEqual(
            host.calls,
            [("history.read", {"session": "session-a", "selector": {"entry": "add14d86"}})],
        )

    def test_a_search_returns_record_matches_with_their_place(self):
        found = {
            "ok": True,
            "matches": [
                {
                    "entry": "9f3c1a",
                    "role": "tool",
                    "preview": "\u2026 llama-swap \u2026",
                    "tokens": 42,
                    "place": "covered",
                },
                {
                    "entry": "b7e210",
                    "role": "user",
                    "preview": "llama-swap again",
                    "tokens": 8,
                    "place": "in_view",
                    "turn": 12,
                },
            ],
            "count": 2,
            "truncated": False,
        }
        history, host = history_namespace({"history.search": found})
        result = asyncio.run(history.search({"query": "llama-swap"}))
        self.assertIs(result, found)
        self.assertEqual(result["matches"][0]["place"], "covered")
        self.assertEqual(result["matches"][1]["turn"], 12)
        self.assertEqual(
            host.calls,
            [("history.search", {"session": "session-a", "selector": {"query": "llama-swap"}})],
        )

        asyncio.run(history.search({"query": "llama-swap", "scope": "view"}))
        self.assertEqual(host.calls[-1][1]["selector"], {"query": "llama-swap", "scope": "view"})

    def test_an_empty_query_refusal_is_returned_unchanged(self):
        refusal = {
            "ok": False,
            "error": {
                "kind": "bad-selector",
                "method": "search",
                "selector": {"query": ""},
                "message": "query must be a non-empty string",
                "fix": None,
            },
        }
        history, host = history_namespace({"history.search": refusal})
        result = asyncio.run(history.search({"query": ""}))
        self.assertIs(result, refusal)
        self.assertEqual(result["error"]["kind"], "bad-selector")
        self.assertEqual(host.calls[-1][1], {"session": "session-a", "selector": {"query": ""}})

    def test_status_findings_feed_read_and_edit_unchanged(self):
        reply = {
            "ok": True,
            "action": "replaced",
            "turns": [[37, 37]],
            "before": {"entries": 42, "estimate": 92151},
            "after": {"entries": 30, "estimate": 73900},
            "used_after": 74120,
            "kept_notes": 0,
            "widened": False,
        }
        history, host = history_namespace({"history.status": STATUS, "history.edit": reply, "history.read": STATUS})
        status = asyncio.run(history.status())
        selector = status["largest"][0]["selector"]
        asyncio.run(history.read(selector))
        receipt = asyncio.run(history.edit(selector, text="3 dumps, same schema"))
        self.assertEqual(
            [payload["selector"] for _, payload in host.calls[1:]],
            [{"turn": 37}, {"turn": 37, "text": "3 dumps, same schema"}],
        )
        self.assertEqual(receipt["turns"], [[37, 37]], "the pre-edit bounds reach the model")
        self.assertEqual(receipt["used_after"], 74120)
        self.assertFalse(receipt["widened"])

    def test_edit_puts_text_in_the_one_selector_dict(self):
        history, host = history_namespace({"history.edit": {"ok": True, "action": "appended", "turns": []}})
        asyncio.run(history.edit({"at_end": True}, text="STATE: reading"))
        asyncio.run(history.edit({"turn": 4, "text": "dropped"}))
        self.assertEqual(
            [payload["selector"] for _, payload in host.calls],
            [{"at_end": True, "text": "STATE: reading"}, {"turn": 4, "text": "dropped"}],
        )

    def test_a_refusal_is_returned_rather_than_raised_and_writes_nothing(self):
        refusal = {
            "ok": False,
            "error": {
                "kind": "out-of-range",
                "method": "edit",
                "selector": {"turn": 99},
                "message": "turn 99 is not addressable",
                "fix": {"turns": [1, 4]},
            },
        }
        history, host = history_namespace({"history.edit": refusal})
        result = asyncio.run(history.edit({"turn": 99}, text="x"))
        self.assertIs(result, refusal)
        self.assertEqual(result["error"]["fix"], {"turns": [1, 4]})
        self.assertEqual(len(host.writes), 1)

    def test_a_selector_that_is_not_a_dict_never_reaches_the_host(self):
        history, host = history_namespace()
        for call in (
            lambda: asyncio.run(history.read(12)),
            lambda: asyncio.run(history.read(slice(12, 19))),
            lambda: asyncio.run(history.read("a1b2c3d4")),
            lambda: asyncio.run(history.search(12)),
            lambda: asyncio.run(history.search("query")),
            lambda: asyncio.run(history.edit({"turn": 4}, text=5)),
        ):
            with self.assertRaises(TypeError):
                call()
        self.assertEqual(host.calls, [])

    def test_a_reply_outside_the_result_shape_raises(self):
        history, _ = history_namespace({"history.status": {"status": "error"}})
        with self.assertRaises(RuntimeError):
            asyncio.run(history.status())


class HistorySnapshotTest(unittest.TestCase):
    def test_live_history_references_are_never_snapshotted(self):
        import tempfile

        from rlm import repl

        self.assertIn("history", repl._ALWAYS_SKIP)
        self.assertIn("history", repl._RESTORE_SKIP)
        self.assertIn("_prime_agent_history_namespace", repl._RESTORE_SKIP)
        namespace = HistoryNamespace("session-a")
        ns = {"history": namespace, "alias": namespace, "keep": {"answer": 42}}
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "snapshot")
            result = repl._snapshot_state(ns, path, path + ".json", 1 << 20, 1 << 20)
        self.assertEqual(result["saved"], ["keep"])
        self.assertEqual({entry["name"] for entry in result["skipped"]}, {"alias"})
        self.assertTrue(
            all("live history references" in entry["reason"] for entry in result["skipped"])
        )


if __name__ == "__main__":
    unittest.main()

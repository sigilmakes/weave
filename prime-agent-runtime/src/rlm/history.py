"""The session's history: how full the request is, the exact text of one view
region or recorded row, the rows a search matches, and one write.

Four coroutines, four jobs, and every call is one host round trip.

* ``status()``: the tokens the next request carries (``used``), the model's
  ``window``, the walk's own ``estimate``, ``messages`` — how many messages the
  request sends — ``largest``, the biggest settled entries, each carrying a
  turn selector that ``read`` and ``edit`` accept, and
  ``hidden``/``hidden_estimate``, the rows the view leaves out, with
  ``unpaired_calls`` for the calls a request cannot carry without a result, and
  ``skipped_edits`` for the edits whose anchors no longer resolve.
* ``read(selector)``: the exact text of one region, one item per turn, with the
  call's ``tokens`` and a ``truncated`` flag when the text did not fit.
* ``read({"entry": "add14d86"})``: the exact text one recorded row stores, even
  when the live view hides, covers, replaces, or cannot reach it. The result
  carries the row's ``entry``, ``text``, ``tokens``, and ``truncated``. An edit
  row returns the text it carries: the legacy inserted changes, the notes of a
  composition commit, or a legacy note. Reading composes no view and makes no
  row editable.
* ``search(selector)``: the rows whose text contains the query as a
  case-insensitive literal; surrounding whitespace in the query is ignored. The
  default ``record`` scope searches every recorded row in every branch,
  including rows the view hides, covers, or drops and rows on other branches.
  ``scope: "view"`` searches only the rows the request carries. Up to 20
  ``matches`` report the owning ``entry`` id, ``role``, a 120-character
  ``preview`` around the first hit, ``tokens``, ``place``, and ``turn`` when the
  matched text sits in the current view; ``count`` is every match found, so
  ``truncated`` says more exist than were returned. ``place`` is ``in_view``,
  ``dropped``, ``covered``, ``unpaired``, ``off_path``, ``not_sent``, or
  ``stale``. Text an edit inserted or appended is searched and read through the
  edit row that carries it, so every id names a recorded row. A search writes
  nothing.
* ``edit(selector, text="")``: replace the span with ``text``; empty text
  drops it; ``{"at_end": True}`` appends a note the request never carries,
  which ``read`` can still show.

A read or edit selector is a one-key dict: ``{"turn": 12}``,
``{"turns": [12, 19]}`` (a contiguous range, where ``19`` may be ``None`` for
the newest settled turn), ``{"last": 3}``, ``{"label": "checkpoint"}``,
``{"entry": "add14d86"}`` for ``read`` only, and ``{"at_end": True}`` for
``edit`` only. A search dict carries ``query`` and an optional ``scope`` of
``record`` (the default) or ``view``. Turn 1 is the oldest turn of the current
request, and the newest turn is the one being served, so no call rewrites it;
numbers are recomputed from the current view on every call.

``edit`` answers with ``action`` (``replaced``, ``dropped``, or ``appended``),
``turns``, the pre-edit turn bounds it edited after widening, the view's
``before`` and ``after`` size, ``used_after``, the request figure the next
status reports, ``kept_notes``, inserted notes the edit left in place, and
``widened``, whether the span grew to whole turns or to keep a tool pair. A
refusal is data too: ``{"ok": False, "error": {"kind", "method", "selector",
"message", "fix"}}``, where ``fix``, when present, is a selector the same call
accepts. A refusal writes nothing.
"""

from __future__ import annotations

from collections.abc import Awaitable, Callable
from typing import Any

__all__ = ["HistoryNamespace"]

Transport = Callable[[str, dict[str, Any]], Awaitable[Any]]


async def _native_request(kind: str, payload: dict[str, Any]) -> Any:
    from . import host_request

    return await host_request(kind, payload)


def _selector(selector: Any) -> dict[str, Any]:
    if not isinstance(selector, dict):
        raise TypeError("history selector must be a dict with one key, e.g. {'turn': 12}")
    return dict(selector)


def _search(selector: Any) -> dict[str, Any]:
    if not isinstance(selector, dict):
        raise TypeError("history search must be a dict with `query` and an optional `scope`")
    return dict(selector)


def _result(payload: Any, method: str) -> dict[str, Any]:
    if not isinstance(payload, dict) or not isinstance(payload.get("ok"), bool):
        raise RuntimeError(f"history.{method} returned an invalid result")
    return payload


class HistoryNamespace:
    """The session's history, bound to one session identity."""

    def __init__(self, session: str, *, transport: Transport = _native_request) -> None:
        if not isinstance(session, str) or not session:
            raise ValueError("history namespace requires a non-empty session identity")
        self._session = session
        self._transport = transport

    @property
    def session(self) -> str:
        return self._session

    async def status(self) -> dict[str, Any]:
        payload = await self._transport("history.status", {"session": self._session})
        return _result(payload, "status")

    async def read(self, selector: dict[str, Any]) -> dict[str, Any]:
        payload = await self._transport(
            "history.read", {"session": self._session, "selector": _selector(selector)}
        )
        return _result(payload, "read")

    async def search(self, selector: dict[str, Any]) -> dict[str, Any]:
        payload = await self._transport(
            "history.search", {"session": self._session, "selector": _search(selector)}
        )
        return _result(payload, "search")

    async def edit(self, selector: dict[str, Any], text: str | None = None) -> dict[str, Any]:
        request = _selector(selector)
        if text is not None:
            if not isinstance(text, str):
                raise TypeError("history.edit text must be a str")
            request["text"] = text
        payload = await self._transport(
            "history.edit", {"session": self._session, "selector": request}
        )
        return _result(payload, "edit")

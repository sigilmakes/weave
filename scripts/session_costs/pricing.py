"""Price-map loading and USD cost arithmetic.

Two artifacts feed this module:

  prices.json          per-model rates; the top-level rates are the model's
                       default (off-peak) rate where a model has periods
  prices.periods.json  per-model peak / off_peak rates (authoritative)

Rates are read as Decimal so each product is exact before rounding. Nothing
about a model id or a rate is hardcoded here.
"""

import hashlib
import json
import math
import os
from datetime import datetime, timezone
from decimal import Decimal, ROUND_HALF_UP

SCHEMA = 1
MICRO = Decimal("0.000001")
PER_TOKENS = Decimal(1000000)
COST_KEYS = ("input", "output", "cacheRead", "cacheWrite", "total")
PERIOD_PEAK = "peak"
PERIOD_OFF_PEAK = "off_peak"
PERIOD_FLAT = "flat"
PERIODS = (PERIOD_PEAK, PERIOD_OFF_PEAK, PERIOD_FLAT)
NON_TOKEN_MODELS = ("web_search", "web_fetch")

DEFAULT_RULE = {
    "timezone": "UTC",
    "peak_windows_utc": [["12:00", "18:00"]],
    "weekdays_only": True,
}
_WEEKDAY_INDEX = {"mon": 0, "tue": 1, "wed": 2, "thu": 3, "fri": 4, "sat": 5, "sun": 6}
_WEEKDAYS = frozenset(range(5))
_ALL_DAYS = frozenset(range(7))
MINUTES_PER_DAY = 24 * 60


class PriceError(ValueError):
    pass


class Rates:
    __slots__ = ("input", "cached", "output", "cache_write")

    def __init__(self, input_rate, cached_rate, output_rate, cache_write_rate):
        self.input = input_rate
        self.cached = cached_rate
        self.output = output_rate
        self.cache_write = cache_write_rate

    def describe(self):
        return {
            "input_usd_per_mtok": str(self.input),
            "cached_input_usd_per_mtok": str(self.cached),
            "output_usd_per_mtok": str(self.output),
            "cache_write_usd_per_mtok": str(self.cache_write),
        }


class ModelPrice:
    __slots__ = ("model", "slug", "source_url", "archived", "flat", "periods",
                 "period_basis", "period_rule")

    def __init__(self, model, slug, source_url, flat, periods, period_basis, archived,
                 period_rule=None):
        self.model = model
        self.slug = slug
        self.source_url = source_url
        self.archived = archived
        self.flat = flat
        self.periods = periods
        self.period_basis = period_basis
        self.period_rule = period_rule or DEFAULT_RULE

    def rates_for(self, period):
        if self.periods is not None:
            return self.periods[period]
        return self.flat

    def default_rates(self):
        if self.periods is not None:
            return self.periods[PERIOD_OFF_PEAK]
        return self.flat


class PriceMap:
    def __init__(self, models, unpriced, meta, periods_meta, period_source):
        self.models = models
        self.unpriced = unpriced
        self.meta = meta
        self.periods_meta = periods_meta
        self.period_source = period_source

    def get(self, model):
        return self.models.get(model)

    def unpriced_reason(self, model):
        return self.unpriced.get(model)

    @property
    def is_stub(self):
        return bool(self.meta.get("stub"))

    def describe(self):
        return {
            "path": self.meta.get("path"),
            "sha256": self.meta.get("sha256"),
            "schema": self.meta.get("schema"),
            "source": self.meta.get("source"),
            "fetched_at": self.meta.get("fetched_at"),
            "rate_basis": self.meta.get("rate_basis"),
            "stub": self.is_stub,
            "period_source_requested": self.period_source,
            "periods_path": (self.periods_meta or {}).get("path"),
            "periods_sha256": (self.periods_meta or {}).get("sha256"),
            "periods_fetched_at": (self.periods_meta or {}).get("fetched_at"),
            "peak_rule": (self.periods_meta or {}).get("peak_rule", DEFAULT_RULE),
            "models": sorted(self.models),
            "unpriced": dict(sorted(self.unpriced.items())),
        }


def _f64(value):
    """The nearest f64 to the exact decimal, which is what Rust parses too."""
    return float(_decimal(value))


def _decimal(value):
    if isinstance(value, Decimal):
        return value
    if isinstance(value, bool) or not isinstance(value, (int, float, str)):
        raise PriceError("rate must be a number")
    return Decimal(str(value))


def _rate(entry, key, default=None, context=""):
    if key not in entry or entry[key] is None:
        if default is not None:
            return default
        raise PriceError("missing rate %r for %s" % (key, context or "model"))
    return _decimal(entry[key])


def _rates_from(entry, context, cache_write_default=Decimal(0)):
    return Rates(
        _f64(_rate(entry, "input_usd_per_mtok", context=context)),
        _f64(_rate(entry, "cached_input_usd_per_mtok", context=context)),
        _f64(_rate(entry, "output_usd_per_mtok", context=context)),
        _f64(_rate(entry, "cache_write_usd_per_mtok", default=cache_write_default,
                   context=context)),
    )


def default_periods_path(prices_path):
    directory = os.path.dirname(os.path.abspath(prices_path))
    return os.path.join(directory, "prices.periods.json")


def load_prices(path, periods_path=None, period_source="auto", discover=True):
    """Load prices.json plus, when present, the prices.periods.json sidecar.

    period_source:
      auto       use the sidecar for any model it covers, top-level otherwise
      periods    use only the sidecar; a model it does not cover is unpriced
      top-level  ignore the sidecar entirely (flat rates, for comparison)
    """
    if period_source not in ("auto", "periods", "top-level"):
        raise PriceError("unknown period source %r" % (period_source,))
    with open(path, "rb") as handle:
        raw_bytes = handle.read()
    raw = json.loads(raw_bytes, parse_float=Decimal)
    if raw.get("schema") != SCHEMA:
        raise PriceError("unsupported price schema %r" % (raw.get("schema"),))

    periods_raw = None
    periods_meta = None
    sidecar = periods_path or default_periods_path(path)
    if period_source != "top-level" and discover and os.path.exists(sidecar):
        with open(sidecar, "rb") as handle:
            sidecar_bytes = handle.read()
        periods_raw = json.loads(sidecar_bytes, parse_float=Decimal)
        if periods_raw.get("schema") not in (None, SCHEMA):
            raise PriceError("unsupported periods schema %r" % (periods_raw.get("schema"),))
        periods_meta = {
            "path": str(sidecar),
            "sha256": hashlib.sha256(sidecar_bytes).hexdigest(),
            "fetched_at": periods_raw.get("fetched_at"),
            "peak_rule": dict(periods_raw.get("peak_rule") or {}),
        }
    period_rule = (periods_meta or {}).get("peak_rule") or DEFAULT_RULE

    period_models = (periods_raw or {}).get("models") or {}
    models = {}
    unpriced = {}
    for model, entry in (raw.get("models") or {}).items():
        if not isinstance(entry, dict):
            raise PriceError("model %r is not an object" % model)
        flat = _rates_from(entry, model)
        periods = None
        basis = "top-level"
        pentry = period_models.get(model)
        if pentry is not None and period_source in ("auto", "periods"):
            block = {}
            for period in (PERIOD_PEAK, PERIOD_OFF_PEAK):
                rates = pentry.get(period)
                if not isinstance(rates, dict):
                    raise PriceError("model %r has no %r rates in the sidecar"
                                     % (model, period))
                block[period] = _rates_from(rates, "%s/%s" % (model, period),
                                            cache_write_default=flat.cache_write)
            periods = block
            basis = "periods"
        if periods is None and period_source == "periods":
            unpriced[model] = "no entry in prices.periods.json"
            continue
        models[model] = ModelPrice(
            model=model,
            slug=entry.get("slug") or model,
            source_url=entry.get("source_url"),
            archived=bool(entry.get("archived")),
            flat=flat,
            periods=periods,
            period_basis=basis,
            period_rule=period_rule,
        )
    if period_source == "periods":
        for model in period_models:
            if model in models:
                continue
            entry = period_models[model]
            block = {}
            for period in (PERIOD_PEAK, PERIOD_OFF_PEAK):
                block[period] = _rates_from(entry.get(period) or {},
                                           "%s/%s" % (model, period))
            models[model] = ModelPrice(model, model, None, None, block, "periods", False,
                                       period_rule)
    for entry in raw.get("unpriced") or []:
        if isinstance(entry, dict) and entry.get("model"):
            unpriced.setdefault(entry["model"], entry.get("reason") or "")
    for name in NON_TOKEN_MODELS:
        unpriced.pop(name, None)
    meta = {k: raw.get(k) for k in ("schema", "source", "fetched_at", "stub", "rate_basis")}
    if not meta["rate_basis"]:
        bases = sorted({(entry or {}).get("rate_basis") for entry in
                        (raw.get("models") or {}).values() if isinstance(entry, dict)
                        and (entry or {}).get("rate_basis")})
        meta["rate_basis"] = ", ".join(bases) or None
    meta["path"] = str(path)
    meta["sha256"] = hashlib.sha256(raw_bytes).hexdigest()
    return PriceMap(models, unpriced, meta, periods_meta, period_source)


def _minutes(value, context):
    '''Clock text ("HH:MM") or an hour number, as minutes after midnight.'''
    if isinstance(value, bool):
        raise PriceError("bad time %r for %s" % (value, context))
    if isinstance(value, int):
        return value * 60
    if not isinstance(value, str) or ":" not in value:
        raise PriceError("bad time %r for %s" % (value, context))
    hours, _, minutes = value.partition(":")
    try:
        hours = int(hours)
        minutes = int(minutes)
    except ValueError:
        raise PriceError("bad time %r for %s" % (value, context))
    if not 0 <= hours <= 24 or not 0 <= minutes < 60:
        raise PriceError("bad time %r for %s" % (value, context))
    if hours == 24 and minutes:
        raise PriceError("bad time %r for %s" % (value, context))
    return hours * 60 + minutes


def parse_schedule(rule):
    '''(peak weekdays, [(start, end)] in minutes) from a peak_rule object.

    peak_windows_utc, when present, is the schedule: a list of ["HH:MM", "HH:MM"]
    pairs, where "24:00" is the end of the day and a window whose end is before
    its start wraps past midnight. weekdays_only picks Monday to Friday or every
    day. Without peak_windows_utc a single legacy peak_start_hour/peak_end_hour
    window is used. Anything absent falls back to DEFAULT_RULE: 12:00-18:00 UTC,
    Monday to Friday.
    '''
    rule = rule or {}
    raw_windows = rule.get("peak_windows_utc")
    if raw_windows is None:
        start = int(rule.get("peak_start_hour", 12)) * 60
        end = int(rule.get("peak_end_hour", 18)) * 60
        windows = [(start, end)]
    else:
        if not isinstance(raw_windows, list) or not raw_windows:
            raise PriceError("peak_windows_utc must be a non-empty list")
        windows = []
        for pair in raw_windows:
            if not isinstance(pair, (list, tuple)) or len(pair) != 2:
                raise PriceError("peak window %r is not a [start, end] pair" % (pair,))
            start = _minutes(pair[0], "peak window start")
            end = _minutes(pair[1], "peak window end")
            if start >= MINUTES_PER_DAY:
                raise PriceError("peak window start %r is not a time of day" % (pair[0],))
            windows.append((start, min(end, MINUTES_PER_DAY)))
    days = rule.get("weekdays")
    if days:
        weekdays = frozenset(_WEEKDAY_INDEX[str(day).lower()[:3]] for day in days)
    elif rule.get("weekdays_only") is False:
        weekdays = _ALL_DAYS
    else:
        weekdays = _WEEKDAYS
    return weekdays, windows


def rule_text(rule=None):
    '''The schedule as one clause, for reports.'''
    weekdays, windows = parse_schedule(rule)
    if weekdays == _WEEKDAYS:
        days = "Mon-Fri"
    elif weekdays == _ALL_DAYS:
        days = "every day"
    else:
        days = ", ".join(name.title() for name, index in sorted(_WEEKDAY_INDEX.items(),
                                                                key=lambda pair: pair[1])
                         if index in weekdays)
    spans = []
    for start, end in windows:
        if start == 0 and end == MINUTES_PER_DAY:
            return "all day, %s, UTC" % days
        spans.append("%02d:%02d-%02d:%02d" % (start // 60, start % 60, end // 60, end % 60))
    return "%s %s UTC, off-peak otherwise" % (days, ", ".join(spans))


def period_for(epoch_ms, rule=None):
    '''peak inside the rule's windows on its weekdays, off_peak everywhere else.'''
    weekdays, windows = parse_schedule(rule)
    moment = datetime.fromtimestamp(epoch_ms / 1000.0, tz=timezone.utc)
    if moment.weekday() in weekdays:
        minute = moment.hour * 60 + moment.minute
        for start, end in windows:
            if start <= end and start <= minute < end:
                return PERIOD_PEAK
            if start > end and (minute >= start or minute < end):
                return PERIOD_PEAK
    return PERIOD_OFF_PEAK


def compute_cost(tokens, rates):
    """Cost in USD for one row, as f64, exactly as Weave computes it.

    crates/pa-ai/src/models.rs calculate_cost_values:
        component = (rate_usd_per_mtok / 1_000_000.0) * tokens
        total     = input + output + cache_read + cache_write
    The operation order matters for the resulting bits, so it is reproduced
    literally: divide first, multiply second, add left to right.
    """
    input_cost = (rates.input / 1000000.0) * float(tokens["input"])
    output_cost = (rates.output / 1000000.0) * float(tokens["output"])
    cache_read_cost = (rates.cached / 1000000.0) * float(tokens["cacheRead"])
    cache_write_cost = (rates.cache_write / 1000000.0) * float(tokens["cacheWrite"])
    return {
        "input": input_cost,
        "output": output_cost,
        "cacheRead": cache_read_cost,
        "cacheWrite": cache_write_cost,
        "total": input_cost + output_cost + cache_read_cost + cache_write_cost,
    }


def f64_key(value):
    """The value's exact bits, so 0.0 and -0.0 are told apart."""
    return float(value).hex()


def same_cost(a, b, keys=COST_KEYS):
    return all(f64_key(a[key]) == f64_key(b[key]) for key in keys)


def format_serde_f64(value):
    """Shortest round-trip digits, notation as Weave's JSON writer emits it.

    Decimal notation while the leading digit sits in 10**-5 .. 10**15,
    exponent notation outside that, with an explicit sign on a positive
    exponent and no zero padding ("6e-9", "9.99e-6", "1e+16", "0.00001").
    Integral values carry no trailing ".0", matching the "0" that existing
    session logs already hold.
    """
    number = float(value)
    if number != number or number in (float("inf"), float("-inf")):
        raise ValueError("cost is not a finite number")
    if number == 0.0:
        return "-0" if math.copysign(1.0, number) < 0 else "0"
    sign, digits, exponent = Decimal(repr(number)).as_tuple()
    digits = list(digits)
    while len(digits) > 1 and digits[-1] == 0:
        digits.pop()
        exponent += 1
    leading = "".join(str(digit) for digit in digits)
    scientific = exponent + len(digits) - 1
    if -5 <= scientific < 16:
        if scientific >= 0:
            if len(leading) <= scientific + 1:
                text = leading + "0" * (scientific + 1 - len(leading))
            else:
                text = leading[:scientific + 1] + "." + leading[scientific + 1:]
        else:
            text = "0." + "0" * (-scientific - 1) + leading
    else:
        mantissa = leading[0] + ("." + leading[1:] if len(leading) > 1 else "")
        text = mantissa + "e" + ("+" if scientific >= 0 else "-") + str(abs(scientific))
    return ("-" if sign else "") + text


def format_usd(value):
    """Display-only formatting for report totals: 6 decimals, never exponent."""
    text = format(Decimal(str(value)).quantize(MICRO, rounding=ROUND_HALF_UP), "f")
    if "." in text:
        text = text.rstrip("0").rstrip(".")
    if text in ("", "-0"):
        return "0"
    return text


FORMAT_POLICY = """Value policy (must match what Weave itself writes)
  component = (usd_per_mtok / 1_000_000.0) * tokens        (f64, this order)
  total     = input + output + cacheRead + cacheWrite      (f64, this order)
  No rounding. The stored number is the exact f64 that Weave's own
  calculate_cost_values produces.

Text policy (JSON number formatting)
  Shortest round-trip digits, then notation by the leading digit's place:
  decimal form while it sits at 10**-5 .. 10**15, exponent form outside that,
  with an explicit sign for positive exponents and no zero padding:
  6e-9 -> "6e-9", 1e-6 -> "1e-6", 9.99e-6 -> "9.99e-6", 1e-5 -> "0.00001",
  1.1e-5 -> "0.000011", 0.00029 -> "0.00029", 1e16 -> "1e+16", 0 -> "0".
  Integral values carry no trailing ".0", matching the "0" already present in
  session logs. Every written value round-trips: float(text) == value.

A row is rewritten only when one of its five values differs in its f64 bits
from the value the current rates produce; equality is compared as bits, so a
second run finds every row already correct and changes nothing.

Period pricing
  A row's rates are chosen from that row's own UTC message timestamp:
  peak = a moment inside a peak_windows_utc window on a weekday the rule
  selects (weekdays_only: Monday to Friday, or every day when false); off_peak =
  every other moment, including all weekend. Windows come from the rule as
  ["HH:MM", "HH:MM"] pairs, "24:00" being the end of the day and an end before
  its start wrapping past midnight. The rule is read from prices.periods.json;
  DEFAULT_RULE (12:00-18:00 UTC, Monday to Friday) applies only for a field the
  sidecar omits, and a legacy peak_start_hour/peak_end_hour pair is still read.
"""

//! T-0093 · `Number.prototype.toLocaleString` for the server realm.
//!
//! `QuickJS` has no `Intl`, and its `toLocaleString` ignores both arguments and
//! returns `toString()`. So `₹{amount.toLocaleString("en-IN")}` server-rendered
//! as `₹41500` where every browser shows `₹41,500` — and the lakh grouping
//! Indian readers expect (`12,34,567`) never appeared at all. Silently: no
//! error, just the wrong number on the page.
//!
//! It is appended to the "built-in runtime helpers" prelude fragment, not a
//! fragment of its own: every fragment pays a module load + evaluate on each
//! realm reset, and as its own fragment this cost 23–32 µs per reset (T-0093
//! review, six A/B pairs). It replaces the method with a small formatter for
//! the cases a browser formats without `Intl` data:
//!
//! - `en-IN` (and `en-IN-…` extensions) → lakh/crore grouping;
//! - any other `en` / `en-…` tag, or no locale at all → thousands grouping;
//! - `minimumFractionDigits` / `maximumFractionDigits`, browser defaults 0–3, rounded half away
//!   from zero as `Intl`'s `halfExpand` does, on the number's shortest decimal form (`1.005` →
//!   `1.01`), as V8 does, not on its binary value;
//! - `NaN`, `±Infinity` and `-0` as a browser prints them.
//!
//! Everything else — another locale, any other option (`style: "currency"`,
//! `useGrouping`, significant digits), a non-number receiver, a magnitude past
//! `1e21` — calls the method it replaced, so it behaves exactly as before.
//!
//! **`Intl` stays undefined.** Code that feature-tests `typeof Intl` must keep
//! seeing the truth; a partial fake would be worse than none.
//!
//! **It cannot throw.** It runs inside every Tier-B render and every action
//! that formats a number, so a fault here is a fault on every page. Every path
//! that is not plain arithmetic on a finite number falls back to the original.
//! The built-ins it uses are captured at install time, the same idiom as the
//! sealed intrinsics, so a package that later patches `String.prototype.slice`
//! cannot change what a price renders as.

/// The fragment's source. Small on purpose: the prelude re-runs at every
/// request boundary (see `prelude_fragments`).
#[must_use]
pub const fn build_number_locale_script() -> &'static str {
    r#"(function () {
  var proto = Number.prototype;
  var original = proto.toLocaleString;
  var call = Function.prototype.call.bind(Function.prototype.call);
  var valueOf = proto.valueOf;
  var slice = String.prototype.slice;
  var lower = String.prototype.toLowerCase;
  var indexOf = String.prototype.indexOf;
  var isArray = Array.isArray;
  var floor = Math.floor;
  var toNumber = Number;
  var toStr = String;
  var DIGITS = '0123456789';

  // 2 = lakh grouping, 3 = thousands, 0 = not ours.
  function grouping(locales) {
    var tag = locales;
    if (isArray(tag)) { tag = tag.length > 0 ? tag[0] : undefined; }
    if (tag === undefined) { return 3; }
    if (typeof tag !== 'string') { return 0; }
    var t = call(lower, tag);
    if (t === 'en-in' || call(indexOf, t, 'en-in-') === 0) { return 2; }
    if (t === 'en' || call(indexOf, t, 'en-') === 0) { return 3; }
    return 0;
  }

  // Read inherited options too, once each, then apply integer coercion.
  // Keep the existing fallback for digit counts outside the supported range.
  function digits(options, name, fallback) {
    var value = options[name];
    if (value === undefined) { return fallback; }
    var n = toNumber(value);
    if (n !== n || n < 0 || n > 20) { return -1; }
    return floor(n);
  }

  // Round the shortest decimal form of `abs` (what String() prints, and what
  // a browser's Intl rounds) half away from zero at `max` fraction digits.
  // Returns [integer digits, fraction digits]. `toFixed` rounds the exact
  // binary value instead: 1.005 is stored as 1.00499..., so it gave 1.00 where
  // every browser prints 1.01.
  function roundHalf(abs, max) {
    var s = toStr(abs);
    var e = call(indexOf, s, 'e');
    var exp = 0;
    if (e >= 0) { exp = toNumber(call(slice, s, e + 1)); s = call(slice, s, 0, e); }
    var dot = call(indexOf, s, '.');
    var digits = dot < 0 ? s : call(slice, s, 0, dot) + call(slice, s, dot + 1);
    var point = (dot < 0 ? s.length : dot) + exp;
    while (point < 1) { digits = '0' + digits; point = point + 1; }
    var keep = point + max;
    while (digits.length < keep) { digits = digits + '0'; }
    var up = digits.length > keep && digits[keep] >= '5';
    digits = call(slice, digits, 0, keep);
    if (up) {
      var i = keep - 1;
      var carried = '';
      while (i >= 0 && digits[i] === '9') { carried = '0' + carried; i = i - 1; }
      if (i < 0) { digits = '1' + carried; point = point + 1; }
      else { digits = call(slice, digits, 0, i) + DIGITS[toNumber(digits[i]) + 1] + carried; }
    }
    return [call(slice, digits, 0, point), call(slice, digits, point)];
  }

  function group(int, size) {
    if (int.length <= 3) { return int; }
    var tail = call(slice, int, int.length - 3);
    var head = call(slice, int, 0, int.length - 3);
    while (head.length > size) {
      tail = call(slice, head, head.length - size) + ',' + tail;
      head = call(slice, head, 0, head.length - size);
    }
    return head + ',' + tail;
  }

  function toLocaleString(locales, options) {
    var x;
    if (typeof this === 'number') { x = this; }
    else if (this instanceof toNumber) { x = call(valueOf, this); }
    else { return call(original, this, locales, options); }
    var size = grouping(locales);
    if (size === 0) { return call(original, this, locales, options); }
    var min = 0;
    var max = 3;
    if (options !== undefined) {
      if (options === null || typeof options !== 'object') {
        return call(original, this, locales, options);
      }
      for (var key in options) {
        if (key !== 'minimumFractionDigits' && key !== 'maximumFractionDigits') {
          return call(original, this, locales, options);
        }
      }
      min = digits(options, 'minimumFractionDigits', 0);
      max = digits(options, 'maximumFractionDigits', min > 3 ? min : 3);
      if (min < 0 || max < 0 || min > max) {
        return call(original, this, locales, options);
      }
    }
    if (x !== x) { return 'NaN'; }
    if (x === Infinity) { return '∞'; }
    if (x === -Infinity) { return '-∞'; }
    var negative = x < 0 || (x === 0 && 1 / x < 0);
    var abs = negative ? -x : x;
    if (abs >= 1e21) { return call(original, this, locales, options); }
    var parts = roundHalf(abs, max);
    var int = parts[0];
    var frac = parts[1];
    while (frac.length > min && frac[frac.length - 1] === '0') {
      frac = call(slice, frac, 0, frac.length - 1);
    }
    var out = group(int, size);
    if (frac.length > 0) { out = out + '.' + frac; }
    return negative ? '-' + out : out;
  }

  Object.defineProperty(proto, 'toLocaleString', {
    value: toLocaleString,
    writable: true,
    enumerable: false,
    configurable: true
  });
})();"#
}

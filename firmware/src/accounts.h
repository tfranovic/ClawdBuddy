#pragma once
#include <stdint.h>
#include <stdbool.h>
#include "data.h"

// More than one account: the app sends every account's limits as `ac`, which
// of them the classic usage fields describe as `ai`, and each desk's account
// as `ta` (docs/protocol.md). The board then has one limits page per account
// and an office (or more) per account. Pure: no Arduino, no LVGL, so it runs
// in the native unit tests (test_accounts).
//
// Without `ac` nothing here changes anything: one page, page 0, the classic
// fields, as before.

// `ac`: "palocal,45,120,28,4000|wawork,0,-1,61,2500". Each entry is a kind
// (`p` `w` `e`), a provider (`a` `o`), a label of 1-8 of [A-Za-z0-9._-], then
// four integers (`?` all four: no reading yet). At most `max` entries are
// read. Returns how many; 0 when absent or when any entry is malformed (the
// indices in `ai` and `ta` would no longer line up, so none is trusted).
int  acct_parse(const char* ac, AcctEntry* out, int max);

// `ta`: one character per desk, `0`-`9` an index into `ac`, anything else
// (`-`) unknown, which reads -1, as does an index past `count`. Returns the
// desks read (at most `max`).
int  acct_parse_ta(const char* ta, int count, int8_t* out, int max);

// The numbers to draw page `page` with. The page the classic fields describe
// (`ai`), or every page without `ac`, is `*base` itself; another is `*base`
// with its usage taken from its `ac` entry: no Fable, no Codex reset credits,
// no billing period (time_pct -1), status "unknown", and an unknown % as -1.
void acct_page_usage(const UsageData* base, int page, UsageData* out);

// What the pet eats from an entry: its main meter (`s`, or `w` for a week-only
// account); -1 unknown.
int  acct_main_pct(const AcctEntry* e);

// ── The views in a ring ─────────────────────────────────────────────────────
// Positions 0 .. pages-1 are the limits pages, pages .. pages+offices-1 the
// offices. A side tap steps one either way, round the end. A ring of one view
// stays where it is.
int  acct_ring_step(int pos, int pages, int offices, bool right);

// Which limits page is up. The board follows the app's `ai` (the account whose
// usage rose last) unless a side tap chose a view within ACCT_PIN_MS.
#define ACCT_PIN_MS 60000u

struct AcctPages {
    int8_t   pages;     // 1 without `ac`
    int8_t   ai;
    int8_t   page;      // the limits page shown (behind the office, when that's up)
    bool     pinned;    // a side tap within ACCT_PIN_MS
    uint32_t tap_ms;
};

void acct_pages_init(AcctPages* p);
// A payload: `n` entries in `ac` (0 = none) and `ai`. True when `page` moved.
bool acct_pages_set(AcctPages* p, int n, int ai, uint32_t now_ms);
// A side tap that brought up limits page `page`, or an office (-1): the view
// stays the user's choice for ACCT_PIN_MS from now.
void acct_pages_tap(AcctPages* p, int page, uint32_t now_ms);
// Time passing: once the pin runs out, back to `ai`. True when `page` moved.
bool acct_pages_tick(AcctPages* p, uint32_t now_ms);

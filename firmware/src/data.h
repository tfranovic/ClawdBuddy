#pragma once
#include <stdint.h>
#include "theme_palette.h"

// `ac`: every account's limits, when the app watches two or more (accounts.h).
#define ACCT_MAX   4     // entries in `ac`, at most
#define ACCT_LABEL 9     // a label's 1-8 characters and the NUL
#define ACCT_DESKS 12    // `ta`: one per desk in `tm` (TEAM_MAX)

struct AcctEntry {
    char    kind;               // 'p' 5-hour + week, 'w' week only, 'e' spend-capped
    char    prov;               // 'a' Claude, 'o' Codex
    char    label[ACCT_LABEL];  // "work"
    bool    known;              // false: no reading yet (`?` numbers)
    int16_t s;                  // % (spend % for 'e'); -1 unknown or not started
    int32_t sr;                 // minutes to the reset; -1 unknown or not started
    int16_t w;                  // weekly %; -1 unknown (always for 'e')
    int32_t wr;                 // minutes to the weekly reset; -1 unknown
};

// Plain data, no Arduino types, so payload parsing and the signal logic can be
// unit-tested on the host (test/test_signals).

struct UsageData {
    float session_pct;       // utilization 0-100 (5h window Pro/Max; spending % Enterprise)
    int session_reset_mins;  // minutes until reset
    float weekly_pct;        // 7-day utilization (Pro/Max only; 0 for Enterprise)
    int weekly_reset_mins;   // minutes until weekly reset (Pro/Max only)
    int16_t fable_pct;       // `wf` Fable's weekly % of its own limit (0-999); -1 = absent
                             //   (unknown or no Fable limit): no overlay (fable.h)
    char status[16];         // "allowed", "limited", etc.
    char last_tool[36];      // `lt` the last tool a session ran ("my-project: Bash"); "" = absent
    bool chime;              // play the session-reset chime; false unless the app opts in
    bool beep;               // Claude needs attention: play the chime once for this packet
    char alert_msg[128];     // attention message for the status line; empty = no alert
    bool alert_clear;        // the session moved on: end the alert
    bool enterprise;         // true = Enterprise spending-limit account
    bool weekly_only;        // true = no 5-hour limit (acct "week", verified Ultra):
                             //   session_pct / session_reset_mins carry the week,
                             //   copied from w / wr by payload_parse
    bool codex;              // `pv` "codex": an OpenAI Codex account (a trial). The
                             //   numbers are drawn on the Codex screen (white bars,
                             //   "Codex" pill) and never reach Clawd's rate math
    int16_t resets_held;     // `rc` Codex reset credits held (0-999); -1 = absent:
                             //   no Resets card
    int8_t  resets_expiry_n; // `rx` how many expiry dates came (0-10); -1 = absent
    char    resets_expiry[10][8]; // `rx` each held credit's expiry, host-local
                             //   ("Dec 1"), soonest first
    int time_pct;            // 0-100: fraction of billing period elapsed (Enterprise)
    int period_days;         // total billing period length in days (Enterprise)
    char reset_date[12];     // formatted reset date e.g. "Jul 1" (Enterprise)
    long clock_epoch;        // local wall-clock epoch (s) from the app; 0 = not provided
    int  clock_fmt;          // 12 or 24 (hour format from the app); defaults to 24
    // ---- Fast clock (Claude Code hooks via the app). All optional: an older
    // app sends none of them and the fields read as "absent" below, which
    // the signal logic treats exactly like "no hooks installed".
    int8_t   activity;       // `a`  0-3 tool-call activity level; -1 = absent
    char     event;          // `e`  latest hook event: 'p' prompt, 's' stop,
                             //      'b' back after a gap; '\0' = absent. Other
                             //      chars pass through for forward compat.
    bool     has_event_seq;  // `es` present
    uint32_t event_seq;      // `es` sequence number; react once per change
    int16_t  sessions;       // `n`  sessions with a hook event in the last 5 min; -1 = absent
    bool     replay;         // `rp` 1 = the usage numbers repeat the last poll;
                             //      the rate math and reset detection skip it
    int8_t   liveliness;     // `lv` 1-5 (clamped); -1 = absent (keep the saved level)
    int16_t  attn_anim_s;    // `aa` attention animation, seconds 0-120 (0 = off); -1 = absent
    int8_t   team_view;      // `tv` 1 = the agent team view is on, 0 = off; -1 = absent
    int8_t   team_skin;      // from `tv`: 0 = desks, 1 = cubicles; -1 = absent or off
    bool     has_team;       // `tm` present
    char     team[224];      // `tm`: the team view's desks (team_core.h)
    char     team_extra[52]; // `tx`: four characters more per desk; "" = absent
    bool     has_detail;     // `td` present
    char     detail[208];    // `td`: one desk's detail card ("a3|title|line|...")
    int8_t   pet_mood;       // `ps` first digit, 0-4: the pet's mood from the app; -1 = absent
    int8_t   pet_energy;     // `ps` second digit, 0-5; -1 = absent or `-` (the board's own rule)
    bool     pet_energy_own; // `ps` says the energy is the board's to work out
    char     totals[28];     // `ut`: "<uptime s>,<idle s>,<i|w>" (totals.h); "" = absent
    char     tokens[44];     // `tk`: "<tokens this week>,<ever>" (totals.h); "" = absent
    int8_t   away;           // `aw` 1 = nobody is at the computer (an alert waits for
                             //      them instead of timing out), 0 = someone is; -1 = absent
    int8_t   pace_marker;    // `pm` 1 = pace marker on the usage bars, 0 = off; -1 = absent
    int32_t  btn_primary;    // `k1` PRIMARY button action (button_action.h); -1 = absent
    int32_t  btn_secondary;  // `k2` the same for SECONDARY; -1 = absent
    int32_t  btn_pwr;        // `k3` the same for a PWR short press; -1 = absent
    bool     has_theme;      // `th` present and well-formed
    uint32_t theme[TH_COUNT];// `th` the palette, 0xRRGGBB per token (theme_palette.h)
    bool     has_fable_color;// `fc` present and well-formed
    uint32_t fable_color;    // `fc` the Fable overlay's colour, 0xRRGGBB (fable.h)
    int8_t   ac_count;       // `ac` entries; 0 = absent or malformed: one account, as before
    int8_t   ai;             // `ai` the entry the classic fields describe (0 without `ac`)
    AcctEntry ac[ACCT_MAX];  // `ac`, in the app's stable order
    bool     has_ta;         // `ta` present (only ever with `ac`)
    int8_t   ta_n;           // `ta` desks
    int8_t   ta[ACCT_DESKS]; // `ta` each desk's account, an index into ac; -1 = `ai`'s
    bool ok;                 // data parse succeeded
    bool valid;              // false until first successful parse
};

// What session_pct measures: 0 the 5-hour session, 1 the week (weekly_only),
// 2 the spend (enterprise). A change of kind is not a reset or a rise.
static inline int usage_meter_kind(const UsageData* d) {
    return d->enterprise ? 2 : d->weekly_only ? 1 : 0;
}

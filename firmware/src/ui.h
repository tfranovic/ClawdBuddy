#pragma once
#include "data.h"
#include "ble.h"

// The meters room: clock, the two usage cards, the status line, battery and
// the corner Clawd's seat. Rooms, transitions and attention sequencing belong
// to the director (clawd_director.h); ui only draws the meters.

void ui_init(void);
void ui_update(const UsageData* data);
// Pace marker on the Pro/Max usage bars (`pm`, pace.h); redraws the last data.
void ui_set_pace_marker(bool on);
void ui_apply_theme(void);          // repaint everything in the live palette (theme_palette.h)
void ui_tick_anim(void);
void ui_update_ble_status(ble_state_t state, const char* name, const char* mac);
void ui_update_battery(int percent, bool charging, bool usb_power);  // percent < 0 = no battery

// Limits pages, one per account when the app sends `ac` (accounts.h), else
// one. The page shown follows the app's `ai` unless a side tap chose a view
// in the last minute: ui_page_tap(page) shows `page` and pins it,
// ui_page_tap(-1) (an office was chosen) only pins.
int  ui_pages(void);
int  ui_page(void);
void ui_page_tap(int page);

// True while the meters show live numbers (connected, data fresh) rather than
// the pairing hint or the stale-data idle view.
bool ui_meters_live(void);

// The pairing hint (shown while disconnected) is on screen.
bool ui_pair_hint_visible(void);

enum PairHint {
    PAIR_HINT_NORMAL,    // how to pair on this board
    PAIR_HINT_HOLDING,   // a touch hold toward clearing the pairing is running
    PAIR_HINT_CLEARED,   // bonds were just cleared: ready to pair (reverts by itself)
};
void ui_set_pair_hint(PairHint hint);

// Attention message on the status line (scrolls when long); NULL clears it
// and the whimsical status line resumes.
// Seconds since local midnight by the app's clock; -1 when it sends none.
long ui_clock_seconds(void);
void ui_set_alert_text(const char* message);

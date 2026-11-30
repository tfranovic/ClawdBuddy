#include "accounts.h"
#include <stdlib.h>
#include <string.h>

static bool label_char(char c) {
    return (c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') || (c >= '0' && c <= '9')
        || c == '.' || c == '_' || c == '-';
}

// One number of an entry, from `*p` up to the next ',' or the entry's end.
// `?` reads -1 and says so; any other negative reads -1. False when it isn't
// an integer.
static bool number(const char** p, const char* end, long cap, int32_t* out, bool* unknown) {
    const char* s = *p;
    const char* stop = s;
    while (stop < end && *stop != ',') stop++;
    *unknown = false;
    if (stop - s == 1 && *s == '?') {
        *out = -1;
        *unknown = true;
    } else {
        const char* q = s;
        if (q < stop && *q == '-') q++;
        if (q == stop || stop - q > 9) return false;
        long v = 0;
        for (; q < stop; q++) {
            if (*q < '0' || *q > '9') return false;
            v = v * 10 + (*q - '0');
        }
        if (*s == '-') v = -v;
        *out = (int32_t)(v < 0 ? -1 : v > cap ? cap : v);
    }
    *p = stop < end ? stop + 1 : stop;
    return true;
}

static bool entry(const char* s, const char* end, AcctEntry* e) {
    memset(e, 0, sizeof(*e));
    if (end - s < 3) return false;
    if (s[0] != 'p' && s[0] != 'w' && s[0] != 'e') return false;
    if (s[1] != 'a' && s[1] != 'o') return false;
    e->kind = s[0];
    e->prov = s[1];
    const char* p = s + 2;
    // The label, spaces either side forgiven.
    while (p < end && *p == ' ') p++;
    int n = 0;
    for (; p < end && *p != ',' && *p != ' '; p++) {
        if (!label_char(*p) || n == ACCT_LABEL - 1) return false;
        e->label[n++] = *p;
    }
    while (p < end && *p == ' ') p++;
    if (n == 0 || p >= end || *p != ',') return false;
    p++;
    int32_t v[4];
    int unknown = 0;
    for (int i = 0; i < 4; i++) {
        bool u;
        if (p >= end && i > 0 && p[-1] != ',') return false;   // too few numbers
        if (!number(&p, end, i % 2 ? 999999L : 999L, &v[i], &u)) return false;
        unknown += u;
    }
    if (p < end) return false;                                  // too many
    e->known = unknown < 4;
    e->s = (int16_t)v[0];
    e->sr = v[1];
    e->w = (int16_t)v[2];
    e->wr = v[3];
    return true;
}

int acct_parse(const char* ac, AcctEntry* out, int max) {
    if (!ac || !*ac || max <= 0) return 0;
    int n = 0;
    const char* s = ac;
    while (n < max) {
        const char* end = strchr(s, '|');
        if (!end) end = s + strlen(s);
        if (!entry(s, end, &out[n])) return 0;
        n++;
        if (!*end) break;
        s = end + 1;
    }
    return n;
}

int acct_parse_ta(const char* ta, int count, int8_t* out, int max) {
    if (!ta) return 0;
    int n = 0;
    for (; ta[n] && n < max; n++) {
        const char c = ta[n];
        out[n] = (c >= '0' && c <= '9' && c - '0' < count) ? (int8_t)(c - '0') : (int8_t)-1;
    }
    return n;
}

int acct_main_pct(const AcctEntry* e) {
    return e->kind == 'w' ? e->w : e->s;
}

void acct_page_usage(const UsageData* base, int page, UsageData* out) {
    *out = *base;
    if (base->ac_count <= 0 || page == base->ai || page < 0 || page >= base->ac_count) return;
    const AcctEntry* e = &base->ac[page];
    out->codex = e->prov == 'o';
    out->enterprise = e->kind == 'e';
    out->weekly_only = e->kind == 'w';
    out->weekly_pct = (float)e->w;
    out->weekly_reset_mins = e->wr;
    if (out->weekly_only) {
        out->session_pct = (float)e->w;
        out->session_reset_mins = e->wr;
    } else {
        out->session_pct = (float)e->s;
        out->session_reset_mins = e->sr;
    }
    out->fable_pct = -1;
    out->resets_held = -1;
    out->resets_expiry_n = -1;
    out->time_pct = -1;
    out->period_days = 0;
    out->reset_date[0] = '\0';
    strcpy(out->status, "unknown");
}

// ── The ring ────────────────────────────────────────────────────────────────

int acct_ring_step(int pos, int pages, int offices, bool right) {
    const int n = (pages < 1 ? 1 : pages) + (offices < 0 ? 0 : offices);
    if (n <= 1) return 0;
    return ((pos + (right ? 1 : -1)) % n + n) % n;
}

void acct_pages_init(AcctPages* p) {
    memset(p, 0, sizeof(*p));
    p->pages = 1;
}

bool acct_pages_set(AcctPages* p, int n, int ai, uint32_t now_ms) {
    (void)now_ms;
    const int8_t before = p->page;
    p->pages = (int8_t)(n < 1 ? 1 : n > ACCT_MAX ? ACCT_MAX : n);
    p->ai = (int8_t)(ai < 0 || ai >= p->pages ? 0 : ai);
    if (!p->pinned || p->page >= p->pages) p->page = p->ai;
    return p->page != before;
}

void acct_pages_tap(AcctPages* p, int page, uint32_t now_ms) {
    if (page >= 0 && page < p->pages) p->page = (int8_t)page;
    p->pinned = true;
    p->tap_ms = now_ms;
}

bool acct_pages_tick(AcctPages* p, uint32_t now_ms) {
    if (!p->pinned || now_ms - p->tap_ms < ACCT_PIN_MS) return false;
    p->pinned = false;
    const int8_t before = p->page;
    p->page = p->ai;
    return p->page != before;
}

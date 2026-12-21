// Token Planner — GNOME Shell top-bar indicator.
//
// Shows Claude, Codex and Antigravity usage in the top bar (a small ring gauge
// and a percentage each). Hovering shows a detail card; clicking pins the same
// detail as a menu, with a switch to turn each tracker on or off.
//
// All numbers come from `tokplan --status` (the Rust engine in this repo), run
// on a timer. This file only draws.

import Cairo from 'cairo';
import Clutter from 'gi://Clutter';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import St from 'gi://St';

import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PanelMenu from 'resource:///org/gnome/shell/ui/panelMenu.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';

const POLL_SECS = 60;
const MAX_BACKOFF_SECS = 600;
const FETCH_TIMEOUT_SECS = 45;
const HOVER_OPEN_MS = 180;
const HOVER_CLOSE_MS = 220;

// Status colours: over pace (or nearly out) / getting close / on pace / under pace.
const COLORS = {
    hot: [1.0, 0.42, 0.42],
    warn: [1.0, 0.71, 0.33],
    on: [0.26, 0.82, 0.48],
    cool: [0.29, 0.64, 1.0],
};
const PACE_WORD = {hot: 'over pace', on: 'on pace', cool: 'under pace'};
// `rgb` is the brand colour of the ring in the bar, so the three numbers can be
// told apart at a glance.
const PROVIDERS = [
    {key: 'claude', name: 'Claude', rgb: [0.85, 0.47, 0.34], unit: 'of weekly limit'},
    {key: 'codex', name: 'Codex', rgb: [0.10, 0.76, 0.61], unit: 'of weekly limit'},
    {key: 'antigravity', name: 'Antigravity', rgb: [0.30, 0.55, 0.96], unit: 'used'},
];

function settingsPath() {
    return GLib.build_filenamev([GLib.get_user_config_dir(), 'token-planner', 'indicator.json']);
}

/** Which trackers are switched on: `{claude: true, codex: true, antigravity: true}`. */
function loadEnabled() {
    const enabled = Object.fromEntries(PROVIDERS.map(d => [d.key, true]));
    try {
        const [ok, bytes] = GLib.file_get_contents(settingsPath());
        if (ok) {
            const saved = JSON.parse(new TextDecoder().decode(bytes)).enabled ?? {};
            for (const d of PROVIDERS) {
                if (typeof saved[d.key] === 'boolean')
                    enabled[d.key] = saved[d.key];
            }
        }
    } catch (_e) {
        // No settings yet: everything on.
    }
    return enabled;
}

function saveEnabled(enabled) {
    try {
        const path = settingsPath();
        GLib.mkdir_with_parents(GLib.path_get_dirname(path), 0o755);
        GLib.file_set_contents(path, JSON.stringify({enabled}, null, 2));
    } catch (e) {
        console.warn(`Token Planner: could not save settings: ${e.message}`);
    }
}

function findTokplan() {
    const home = GLib.get_home_dir();
    const candidates = [
        GLib.getenv('TOKPLAN_BIN'),
        `${home}/.token-planner/target/release/tokplan`,
        `${home}/.local/bin/tokplan`,
        `${home}/.cargo/bin/tokplan`,
        GLib.find_program_in_path('tokplan'),
    ];
    for (const c of candidates) {
        if (c && GLib.file_test(c, GLib.FileTest.IS_EXECUTABLE))
            return c;
    }
    return null;
}

/** A provider's headline number is its first bucket. */
function headline(provider) {
    return provider?.buckets?.[0] ?? null;
}

function pct(n) {
    return `${Math.round(n)}%`;
}

function clockTime(epoch) {
    const d = GLib.DateTime.new_from_unix_local(epoch);
    return d ? d.format('%H:%M') : '';
}

// --- Small drawing widgets ---------------------------------------------------

/** Ring gauge for the panel: track + coloured arc for the used fraction. */
function makeRing() {
    const area = new St.DrawingArea({
        style_class: 'tp-panel-ring',
        y_align: Clutter.ActorAlign.CENTER,
    });
    area._frac = 0;
    area._rgb = null;
    area.connect('repaint', () => {
        const cr = area.get_context();
        const [w, h] = area.get_surface_size();
        const lw = Math.max(2, w * 0.17);
        const r = Math.min(w, h) / 2 - lw / 2;
        cr.setLineWidth(lw);
        cr.setSourceRGBA(1, 1, 1, 0.30);
        cr.arc(w / 2, h / 2, r, 0, 2 * Math.PI);
        cr.stroke();
        if (area._rgb && area._frac > 0) {
            const [red, green, blue] = area._rgb;
            cr.setSourceRGBA(red, green, blue, 1);
            cr.setLineCap(Cairo.LineCap.ROUND);
            const start = -Math.PI / 2;
            cr.arc(w / 2, h / 2, r, start, start + 2 * Math.PI * Math.min(1, area._frac));
            cr.stroke();
        }
        cr.$dispose();
    });
    return area;
}

function roundedRect(cr, x, y, w, h, r) {
    r = Math.min(r, w / 2, h / 2);
    cr.newSubPath();
    cr.arc(x + w - r, y + r, r, -Math.PI / 2, 0);
    cr.arc(x + w - r, y + h - r, r, 0, Math.PI / 2);
    cr.arc(x + r, y + h - r, r, Math.PI / 2, Math.PI);
    cr.arc(x + r, y + r, r, Math.PI, 1.5 * Math.PI);
    cr.closePath();
}

/** Progress bar; `ideal` (0-100) draws the on-pace marker when given. */
function makeBar(styleClass, util, status, ideal = null) {
    const area = new St.DrawingArea({style_class: styleClass, x_expand: true});
    area.connect('repaint', () => {
        const cr = area.get_context();
        const [w, h] = area.get_surface_size();
        roundedRect(cr, 0, 0, w, h, h / 2);
        cr.setSourceRGBA(1, 1, 1, 0.11);
        cr.fill();
        const frac = Math.max(0, Math.min(1, util / 100));
        if (frac > 0) {
            const [red, green, blue] = COLORS[status] ?? COLORS.on;
            roundedRect(cr, 0, 0, Math.max(h, w * frac), h, h / 2);
            cr.setSourceRGBA(red, green, blue, 1);
            cr.fill();
        }
        if (ideal !== null) {
            const x = Math.round(w * Math.max(0, Math.min(1, ideal / 100)));
            cr.setSourceRGBA(1, 1, 1, 0.95);
            cr.rectangle(Math.max(0, Math.min(w - 2, x - 1)), 0, 2, h);
            cr.fill();
        }
        cr.$dispose();
    });
    return area;
}

/** 24-hour weekly-usage sparkline. */
function makeSpark(series, status) {
    const area = new St.DrawingArea({style_class: 'tp-spark', x_expand: true});
    area.connect('repaint', () => {
        const cr = area.get_context();
        const [w, h] = area.get_surface_size();
        const t0 = series[0][0];
        const t1 = series[series.length - 1][0];
        let lo = Math.min(...series.map(p => p[1]));
        let hi = Math.max(...series.map(p => p[1]));
        if (hi - lo < 2) {
            hi += 1;
            lo = Math.max(0, lo - 1);
        }
        const px = t => t1 === t0 ? w : ((t - t0) / (t1 - t0)) * w;
        const py = u => h - 3 - ((u - lo) / (hi - lo)) * (h - 6);
        const [red, green, blue] = COLORS[status] ?? COLORS.on;

        cr.moveTo(px(series[0][0]), py(series[0][1]));
        for (const [t, u] of series.slice(1))
            cr.lineTo(px(t), py(u));
        const line = cr.copyPath();
        cr.lineTo(w, h);
        cr.lineTo(0, h);
        cr.closePath();
        cr.setSourceRGBA(red, green, blue, 0.13);
        cr.fill();
        cr.appendPath(line);
        cr.setSourceRGBA(red, green, blue, 1);
        cr.setLineWidth(1.6);
        cr.setLineJoin(Cairo.LineJoin.ROUND);
        cr.stroke();
        cr.$dispose();
    });
    return area;
}

function label(text, styleClass, props = {}) {
    return new St.Label({
        text,
        style_class: styleClass,
        y_align: Clutter.ActorAlign.CENTER,
        ...props,
    });
}

// --- Detail content (shared by the hover card and the pinned menu) -----------

function buildProvider(def, p) {
    const box = new St.BoxLayout({orientation: Clutter.Orientation.VERTICAL, style_class: 'tp-provider'});
    const main = headline(p);

    // Brand dot, name and plan on the left; status pill on the right.
    const top = new St.BoxLayout();
    const [r, g, b] = def.rgb.map(c => Math.round(c * 255));
    top.add_child(new St.Widget({
        style_class: 'tp-dot',
        style: `background-color: rgb(${r},${g},${b});`,
        y_align: Clutter.ActorAlign.CENTER,
    }));
    top.add_child(label(def.name, 'tp-name'));
    if (p?.plan) {
        const plan = label(p.plan.toUpperCase(), 'tp-plan');
        plan.clutter_text.ellipsize = 0; // never shorten the plan name
        top.add_child(plan);
    }
    top.add_child(new St.Widget({x_expand: true}));
    if (main) {
        const word = main.paced
            ? PACE_WORD[main.status] ?? ''
            : `${Math.round(100 - main.util)}% left`;
        top.add_child(label(word, `tp-pill tp-pill-${main.status}`));
    }
    box.add_child(top);

    if (!main) {
        const l = label(p?.error ?? 'Waiting for data…', 'tp-alert', {x_expand: true});
        l.clutter_text.line_wrap = true;
        box.add_child(l);
        return box;
    }

    // Big number + what it is measured against.
    const big = new St.BoxLayout();
    const bottom = {y_align: Clutter.ActorAlign.END};
    big.add_child(label(`${Math.round(main.util)}`, `tp-big tp-${main.status}`, bottom));
    big.add_child(label('%', 'tp-big-unit', bottom));
    let side = def.unit;
    if (main.paced) {
        const sign = main.delta >= 0 ? '+' : '−';
        side += ` · steady pace ${pct(main.ideal)} (${sign}${Math.abs(Math.round(main.delta))})`;
    } else if (main.util > 0) {
        side += ` · most used: ${main.label}`;
    }
    big.add_child(label(side, 'tp-line tp-big-side', bottom));
    box.add_child(big);

    box.add_child(makeBar('tp-bar', main.util, main.status, main.paced ? main.ideal : null));
    box.add_child(label(main.paced
        ? `Projected ${pct(main.projected)} at reset · resets in ${main.resets_in} (${main.resets_at})`
        : `Resets in ${main.resets_in} (${main.resets_at})`, 'tp-line'));
    if (main.exhaustion)
        box.add_child(label(`On track to hit 100% by ${main.exhaustion}`, 'tp-alert'));

    // The other limits: 5-hour window, model-specific caps, per-model quotas.
    // Untouched per-model quotas are summed up in one line instead of a row each.
    const rest = p.buckets.slice(1);
    const subs = rest.filter(x => x.key !== 'model' || x.util >= 0.5);
    const idle = rest.length - subs.length;
    for (const sub of subs) {
        const row = new St.BoxLayout({style_class: 'tp-sub'});
        row.add_child(label(sub.label, 'tp-sub-label'));
        const bar = makeBar('tp-sub-bar', sub.util, sub.status);
        bar.y_align = Clutter.ActorAlign.CENTER;
        row.add_child(bar);
        row.add_child(label(pct(sub.util), 'tp-sub-pct'));
        row.add_child(label(sub.resets_in, 'tp-sub-reset'));
        box.add_child(row);
    }

    if (idle > 0) {
        box.add_child(label(subs.length
            ? `${idle} other models unused`
            : `All ${idle} models unused`, 'tp-line'));
    }

    const burn = [['15m', p.burn?.m15], ['30m', p.burn?.m30], ['1h', p.burn?.m60]]
        .filter(([, v]) => v !== null && v !== undefined)
        .map(([k, v]) => `${k} +${v.toFixed(1)}`);
    if (burn.length)
        box.add_child(label(`Burned  ${burn.join('  ·  ')}  pts of weekly`, 'tp-line'));

    if (p.series?.length >= 3 && p.series.some(pt => pt[1] !== p.series[0][1]))
        box.add_child(makeSpark(p.series, main.status));

    for (const note of p.notes ?? [])
        box.add_child(label(note, 'tp-line'));
    if (p.stale && p.error) {
        const l = label(`Showing last reading — ${p.error}`, 'tp-alert');
        l.clutter_text.line_wrap = true;
        box.add_child(l);
    }
    return box;
}

function buildContent(status, problem, enabled) {
    const content = new St.BoxLayout({orientation: Clutter.Orientation.VERTICAL, style_class: 'tp-content'});

    const head = new St.BoxLayout({style_class: 'tp-head'});
    head.add_child(label('TOKEN PLANNER', 'tp-head-title', {x_expand: true}));
    if (status)
        head.add_child(label(`updated ${clockTime(status.now)}`, 'tp-head-time'));
    content.add_child(head);

    if (problem) {
        const l = label(problem, 'tp-alert');
        l.clutter_text.line_wrap = true;
        content.add_child(l);
    }
    const shown = PROVIDERS.filter(d => enabled[d.key]);
    if (!shown.length) {
        content.add_child(label('All trackers are switched off. Click the indicator to turn one on.', 'tp-line'));
    } else if (status) {
        shown.forEach((def, i) => {
            if (i > 0)
                content.add_child(new St.Widget({style_class: 'tp-divider', x_expand: true}));
            content.add_child(buildProvider(def, status[def.key]?.enabled ? status[def.key] : null));
        });
    } else if (!problem) {
        content.add_child(label('Reading usage…', 'tp-line'));
    }
    return content;
}

// --- The indicator -----------------------------------------------------------

const Indicator = GObject.registerClass(
class TokenPlannerIndicator extends PanelMenu.Button {
    _init() {
        super._init(0.5, 'Token Planner');

        this._status = null;
        this._problem = null;
        this._enabled = loadEnabled();
        this._pollAgain = false;
        this._backoff = 0;
        this._timerId = 0;
        this._hoverOpenId = 0;
        this._hoverCloseId = 0;
        this._cancellable = null;

        // Panel face: ring + percentage per provider.
        const box = new St.BoxLayout({style_class: 'panel-status-indicators-box tp-panel'});
        this._face = {};
        for (const def of PROVIDERS) {
            const group = new St.BoxLayout({style_class: 'tp-panel-group'});
            const ring = makeRing();
            ring._rgb = def.rgb;
            const text = label('–', 'tp-panel-label');
            group.add_child(ring);
            group.add_child(text);
            box.add_child(group);
            this._face[def.key] = {group, ring, text};
        }
        // Shown only when every tracker is switched off, so the menu stays reachable.
        this._offLabel = label('Tokens off', 'tp-panel-off');
        box.add_child(this._offLabel);
        this.add_child(box);

        // Pinned menu (click): the detail content plus actions.
        this._detailItem = new PopupMenu.PopupBaseMenuItem({
            reactive: false,
            can_focus: false,
            style_class: 'tp-menu-item',
        });
        this.menu.addMenuItem(this._detailItem);
        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());
        for (const def of PROVIDERS) {
            const item = new PopupMenu.PopupSwitchMenuItem(`Track ${def.name}`, this._enabled[def.key]);
            item.connect('toggled', (_item, on) => {
                this._enabled[def.key] = on;
                saveEnabled(this._enabled);
                this._render();
                this._poll();
            });
            this.menu.addMenuItem(item);
        }
        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());
        this.menu.addAction('Refresh now', () => this._poll());
        this.menu.addAction('Open Claude usage page', () => {
            Gio.AppInfo.launch_default_for_uri('https://claude.ai/settings/usage', null);
        });

        // Hover card: a plain actor above everything, with no grab, so merely
        // passing the pointer over the bar never takes keyboard focus.
        this._card = new St.BoxLayout({
            orientation: Clutter.Orientation.VERTICAL,
            style_class: 'tp-card',
            visible: false,
            opacity: 0,
            reactive: false,
        });
        Main.uiGroup.add_child(this._card);
        // At shell shutdown the stage goes first; don't touch the card after that.
        this._card.connect('destroy', () => (this._card = null));

        this.connect('notify::hover', () => this._onHover());
        this.menu.connect('open-state-changed', (_m, open) => {
            if (open)
                this._hideCard(true);
        });
        this.connect('destroy', () => this._onDestroy());

        this._render();
        this._poll();
    }

    // -- polling --

    _schedule() {
        if (this._timerId)
            GLib.source_remove(this._timerId);
        const secs = this._backoff > 0 ? this._backoff : POLL_SECS;
        this._timerId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, secs, () => {
            this._timerId = 0;
            this._poll();
            return GLib.SOURCE_REMOVE;
        });
    }

    _poll() {
        if (this._cancellable) {
            this._pollAgain = true; // a read is in flight; go again when it lands
            return;
        }
        const wanted = PROVIDERS.filter(d => this._enabled[d.key]).map(d => d.key);
        if (!wanted.length) {
            if (this._timerId) {
                GLib.source_remove(this._timerId);
                this._timerId = 0;
            }
            return; // nothing to track until a switch is turned back on
        }
        const bin = findTokplan();
        if (!bin) {
            this._problem = 'The tokplan command was not found. Re-run the Token Planner installer, or set TOKPLAN_BIN.';
            this._render();
            this._backoff = MAX_BACKOFF_SECS;
            this._schedule();
            return;
        }

        let proc;
        try {
            proc = Gio.Subprocess.new([bin, '--status', '--only', wanted.join(',')],
                Gio.SubprocessFlags.STDOUT_PIPE | Gio.SubprocessFlags.STDERR_SILENCE);
        } catch (e) {
            this._finish(null, `Could not run tokplan: ${e.message}`);
            return;
        }

        const cancellable = new Gio.Cancellable();
        this._cancellable = cancellable;
        const killId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, FETCH_TIMEOUT_SECS, () => {
            proc.force_exit();
            return GLib.SOURCE_REMOVE;
        });
        this._killId = killId;

        proc.communicate_utf8_async(null, cancellable, (p, res) => {
            if (this._killId === killId) {
                GLib.source_remove(killId);
                this._killId = 0;
            }
            if (cancellable.is_cancelled())
                return; // indicator was destroyed
            let status = null;
            let problem = null;
            try {
                const [, stdout] = p.communicate_utf8_finish(res);
                status = JSON.parse(stdout);
                if (!PROVIDERS.every(d => status?.[d.key]))
                    throw new Error('unexpected output');
            } catch (e) {
                status = null;
                problem = `Could not read usage: ${e.message}`;
            }
            this._finish(status, problem);
        });
    }

    _finish(status, problem) {
        this._cancellable = null;
        if (status)
            this._status = status;
        this._problem = problem;

        // Back off when nothing fresh came back; otherwise keep the normal beat.
        const fresh = status && PROVIDERS.some(d => status[d.key].ok && !status[d.key].stale);
        this._backoff = fresh ? 0
            : Math.min(MAX_BACKOFF_SECS, this._backoff ? this._backoff * 2 : POLL_SECS * 2);

        this._render();
        if (this._pollAgain) {
            this._pollAgain = false;
            this._poll();
        } else {
            this._schedule();
        }
    }

    // -- drawing --

    _render() {
        for (const def of PROVIDERS) {
            const p = this._status?.[def.key];
            const main = p?.enabled ? headline(p) : null;
            const {group, ring, text} = this._face[def.key];
            group.visible = this._enabled[def.key];
            ring._frac = main ? main.util / 100 : 0;
            ring.queue_repaint();
            text.text = main ? pct(main.util) : '–';
            text.opacity = !main || p.stale ? 140 : 255;
            // The number stays plain until it needs attention.
            text.style_class = `tp-panel-label${main && ['hot', 'warn'].includes(main.status) ? ` tp-${main.status}` : ''}`;
        }
        this._offLabel.visible = !PROVIDERS.some(d => this._enabled[d.key]);

        this._detailItem.remove_all_children();
        this._detailItem.add_child(buildContent(this._status, this._problem, this._enabled));
        if (this._card?.visible) {
            this._fillCard();
            this._placeCard();
        }
    }

    _fillCard() {
        this._card.destroy_all_children();
        this._card.add_child(buildContent(this._status, this._problem, this._enabled));
    }

    _placeCard() {
        const monitor = Main.layoutManager.findMonitorForActor(this);
        if (!monitor)
            return;
        const [, natW] = this._card.get_preferred_width(-1);
        const [, natH] = this._card.get_preferred_height(natW);
        const [bx, by] = this.get_transformed_position();
        const [bw, bh] = this.get_transformed_size();
        const gap = 6;
        let x = Math.round(bx + bw / 2 - natW / 2);
        x = Math.max(monitor.x + gap, Math.min(x, monitor.x + monitor.width - natW - gap));
        // Below the bar normally; above it if the bar sits at the bottom.
        let y = Math.round(by + bh + gap);
        if (y + natH > monitor.y + monitor.height)
            y = Math.round(by - natH - gap);
        this._card.set_position(x, y);
    }

    // -- hover --

    _onHover() {
        if (this.hover) {
            if (this._hoverCloseId) {
                GLib.source_remove(this._hoverCloseId);
                this._hoverCloseId = 0;
            }
            if (this._card.visible || this._hoverOpenId || this.menu.isOpen)
                return;
            this._hoverOpenId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, HOVER_OPEN_MS, () => {
                this._hoverOpenId = 0;
                if (this.hover && !this.menu.isOpen)
                    this._showCard();
                return GLib.SOURCE_REMOVE;
            });
        } else {
            if (this._hoverOpenId) {
                GLib.source_remove(this._hoverOpenId);
                this._hoverOpenId = 0;
            }
            if (!this._card.visible || this._hoverCloseId)
                return;
            this._hoverCloseId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, HOVER_CLOSE_MS, () => {
                this._hoverCloseId = 0;
                if (!this.hover)
                    this._hideCard(false);
                return GLib.SOURCE_REMOVE;
            });
        }
    }

    _showCard() {
        this._fillCard();
        this._card.show();
        this._placeCard();
        Main.uiGroup.set_child_above_sibling(this._card, null);
        this._card.remove_all_transitions();
        this._card.ease({
            opacity: 255,
            duration: 140,
            mode: Clutter.AnimationMode.EASE_OUT_QUAD,
        });
    }

    _hideCard(immediately) {
        if (!this._card?.visible)
            return;
        this._card.remove_all_transitions();
        if (immediately) {
            this._card.opacity = 0;
            this._card.hide();
            return;
        }
        this._card.ease({
            opacity: 0,
            duration: 120,
            mode: Clutter.AnimationMode.EASE_OUT_QUAD,
            onComplete: () => this._card.hide(),
        });
    }

    _onDestroy() {
        for (const id of ['_timerId', '_hoverOpenId', '_hoverCloseId', '_killId']) {
            if (this[id]) {
                GLib.source_remove(this[id]);
                this[id] = 0;
            }
        }
        if (this._cancellable) {
            this._cancellable.cancel();
            this._cancellable = null;
        }
        this._card?.destroy();
    }
});

export default class TokenPlannerExtension extends Extension {
    enable() {
        this._indicator = new Indicator();
        Main.panel.addToStatusArea(this.uuid, this._indicator);
    }

    disable() {
        this._indicator?.destroy();
        this._indicator = null;
    }
}

// theme.js — colour theme (system / dark / light) and the accent colour.

import { state } from '../core/state.js';
import { saveSetting } from '../core/db.js';

export const DEFAULT_ACCENT = '#ff5a36';
export const THEMES = ['system', 'dark', 'light'];

const prefersLight = typeof window.matchMedia === 'function'
    ? window.matchMedia('(prefers-color-scheme: light)')
    : null;

// 'system' follows the OS; anything unrecognised falls back to dark.
export function resolveTheme(pref, systemIsLight) {
    if (pref === 'light' || pref === 'dark') return pref;
    if (pref === 'system') return systemIsLight ? 'light' : 'dark';
    return 'dark';
}

export function isValidColor(value) {
    return typeof value === 'string' && /^#[0-9a-fA-F]{6}$/.test(value);
}

export function applyTheme() {
    const theme = resolveTheme(state.settings.theme, !!(prefersLight && prefersLight.matches));
    document.documentElement.dataset.theme = theme;
}

// WCAG relative luminance of a #rrggbb colour (0 black … 1 white).
function luminance(hex) {
    const [r, g, b] = [1, 3, 5].map((i) => {
        const c = parseInt(hex.slice(i, i + 2), 16) / 255;
        return c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
    });
    return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}

const ON_ACCENT_DARK = '#1b0f0b';
const ON_ACCENT_LIGHT = '#ffffff';

// Text colour for accent-filled buttons: whichever of the two reads better.
export function onAccentColor(accent) {
    const contrast = (text) => {
        const [hi, lo] = [luminance(accent), luminance(text)].sort((a, b) => b - a);
        return (hi + 0.05) / (lo + 0.05);
    };
    return contrast(ON_ACCENT_DARK) >= contrast(ON_ACCENT_LIGHT) ? ON_ACCENT_DARK : ON_ACCENT_LIGHT;
}

export function applyAccent() {
    const accent = isValidColor(state.settings.accent) ? state.settings.accent : DEFAULT_ACCENT;
    document.documentElement.style.setProperty('--accent', accent);
    document.documentElement.style.setProperty('--on-accent', onAccentColor(accent));
}

export function setTheme(pref) {
    state.settings.theme = THEMES.includes(pref) ? pref : 'system';
    saveSetting('theme', state.settings.theme);
    applyTheme();
}

export function setAccent(color) {
    if (!isValidColor(color)) return;
    state.settings.accent = color;
    saveSetting('accent', color);
    applyAccent();
}

// Re-resolve "System" when the OS flips between light and dark.
export function watchSystemTheme() {
    if (!prefersLight) return;
    const onChange = () => { if (state.settings.theme === 'system') applyTheme(); };
    if (prefersLight.addEventListener) prefersLight.addEventListener('change', onChange);
}

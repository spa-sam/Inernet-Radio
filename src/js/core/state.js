// state.js — single shared mutable application state.
// Modules import this object and read/write its properties so that all parts
// of the app see the same live values (ES modules cannot reassign each other's
// `let` bindings, hence a single object).

export const state = {
    // App version, resolved at startup from the Tauri runtime (Cargo.toml is the
    // single source of truth). Empty in a plain browser, where it is not shown.
    appVersion: '',

    // Window / layout
    isAlwaysOnTop: false,

    // Timers
    liveTimerInterval: null,
    liveTimerSeconds: 0,
    sleepTimerInterval: null,
    sleepTimerEnd: 0,
    alarmInterval: null,
    alarmTarget: 0,

    // Playback
    currentStation: null,
    isPlaying: false,
    wantPlayback: false,
    reconnectAttempts: 0,
    reconnectTimer: null,
    // True once the current station has actually produced audio. A drop after
    // that gets a much larger reconnect budget than a station that never
    // started (see reconnectBudget() in connection.js).
    hadSuccessfulPlayback: false,
    lastTrackTitle: '',
    // True from the moment a stream is requested until it is stopped or given
    // up. The backend reports on a stream before it is audible (isPlaying).
    streamActive: false,
    // Track title received before playback started, shown once it does.
    pendingTrackTitle: '',
    // True when the current stream's TLS certificate could not be validated and
    // the proxy connected anyway (surfaced as an "unverified" warning).
    insecureStream: false,

    // Collections
    favorites: [],
    customStations: [],
    blacklist: [],
    recentlyPlayed: [],
    trackHistory: [],
    lastStation: null,

    // List navigation
    currentStationsList: [],
    currentStationIndex: -1,

    // Infinite-scroll pagination state for the searchable station list. Only
    // active for searchStations() results; finite lists set active=false so
    // the scroll handler ignores them. Replaced as a whole by beginListView().
    searchPage: { active: false, view: '', query: '', tag: '', offset: 0, loading: false, exhausted: false },

    // Search-as-you-type debounce handle
    searchDebounce: null,

    // HLS playback (hls.js)
    hls: null,
    proxyHlsLoader: null,

    // Proxy port + access token (loaded from backend). The token authorizes
    // /stream requests so the local proxy is not an open relay.
    proxyPort: 0,
    proxyToken: '',

    // Web Audio graph
    audioContext: null,
    analyser: null,
    dataArray: null,
    animationId: null,
    sourceNode: null,
    eqFilters: [],
    compressorNode: null,
    masterGain: null,   // master output gain (drives volume on the PCM path)
    smoothedData: null,
    barPeaks: null, // peak bar positions
    peakHold: null, // hold time before peaks fall

    // PCM playback path (macOS/WebKit): Rust decodes the stream to PCM and it is
    // played through an AudioWorklet so the Web Audio graph (EQ/analyser) is fed.
    // On the <audio> path these stay null/false.
    workletNode: null,      // AudioWorkletNode ('pcm-player')
    workletReady: false,    // worklet module added to the context
    workletActive: false,   // true while the PCM path is the active source
    pcmAbort: null,         // AbortController for the in-flight /pcm fetch

    // Volume / fade
    lastVolumeBeforeMute: 70,
    fadeRAF: null,
    fadeTimer: null,

    // Recording
    isRecording: false,

    // UI misc
    copyResetTimer: null,
    toastContainer: null,

    // Settings (persisted). Bulky regenerable catalogues are NOT kept here —
    // they live in the `caches` store and are loaded on demand (see db.js).
    settings: {
        volume: 70,
        compactMode: false,
        wideMode: false,
        visualizerEnabled: true,
        visualizerColor: '#ff5a36',
        visualizerStyle: 'bars',
        visualizerSensitivity: 1.0,
        eqEnabled: false,
        eqGains: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        normalizeEnabled: false,
        recordSplit: false,
        recordAskPath: true,  // false + recordDir set = one-click recording, no dialog
        recordDir: '',
        theme: 'dark',        // 'system' | 'dark' | 'light'
        accent: '#ff5a36',
        language: 'auto',     // 'auto' | 'en' | 'uk'
        closeToTray: false,
        notifySongs: null,    // null = follow the OS permission (legacy behaviour)
        alarmEnabled: false,
        alarmTime: '07:00',
        genrePresets: null,
        // Unified-search source toggles (M3U off by default — heavy to index)
        sources: { radioBrowser: true, somafm: true, m3u: false, custom: true },
        radioMainWidth: null, // px width of the player column in wide view (resizable)
        favoritesOrder: [],
        customOrder: []
    }
};

// Switch the main station list to a new view (a search, favorites, a catalogue)
// and return its descriptor. A loader that awaits compares it with
// state.searchPage afterwards: when they differ the user has moved on, and the
// late result must not be drawn into the newer list.
export function beginListView(props = {}) {
    state.searchPage = {
        active: false, view: '', query: '', tag: '',
        offset: 0, loading: false, exhausted: false,
        ...props
    };
    return state.searchPage;
}

// Plays live MP3 / AAC streams through Media Source Extensions: the stream is
// fetched here and handed to the <audio> element piece by piece.
//
// Pointing the element at the stream URL is simpler, but Edge / WebView2 159
// then waits for about 1 MiB of data before it starts (up to a minute of
// silence): https://github.com/MicrosoftEdge/WebView2Feedback/issues/5858

import { dom } from '../../core/dom.js';
import { getProxiedUrl } from './proxy.js';
import { isWebKit } from '../../core/util.js';

// Seconds buffered before playback starts, and again after it ran dry.
const PREBUFFER_S = 1.5;
// Stop reading while this much is buffered ahead (servers may send a burst, and
// a finite file would otherwise be downloaded whole).
const MAX_AHEAD_S = 60;
// Without a single playable frame in this much data, the stream is not what its
// Content-Type claims.
const MAX_SILENT_BYTES = 64 * 1024;
// Played audio is dropped once more than MAX_BEHIND_S of it has piled up.
const MAX_BEHIND_S = 30;
const KEEP_BEHIND_S = 10;

// Streams whose data the browser refused here despite a matching Content-Type.
// They take the plain <audio> path from then on.
const rejectedUrls = new Set();

let session = null; // AbortController of the running stream

// The SourceBuffer type for a stream's Content-Type; '' when it has to be
// played by the <audio> element itself (Ogg, FLAC, …).
export function mseTypeFor(contentType) {
    const type = (contentType || '').split(';')[0].trim().toLowerCase();
    if (['audio/mpeg', 'audio/mp3', 'audio/x-mpeg', 'audio/x-mp3'].includes(type)) return 'audio/mpeg';
    if (['audio/aac', 'audio/aacp', 'audio/x-aac', 'audio/x-aacp'].includes(type)) return 'audio/aac';
    return '';
}

// Whether to try this path. Needs the proxy: it makes any station readable with
// fetch() and strips the ICY metadata out of the audio.
export function canUseMse(url) {
    return !isWebKit && typeof MediaSource !== 'undefined'
        && getProxiedUrl(url) !== url && !rejectedUrls.has(url);
}

export function stopMse() {
    if (session) session.abort();
    session = null;
}

// Resolve on `type`, reject on 'error' or when the stream is stopped.
function once(target, type, signal) {
    return new Promise((resolve, reject) => {
        const done = new AbortController();
        const settle = (fn, value) => { done.abort(); fn(value); };
        const options = { signal: done.signal };
        target.addEventListener(type, () => settle(resolve), options);
        target.addEventListener('error', () => settle(reject, new Error('audio data rejected')), options);
        signal.addEventListener('abort', () => settle(reject, signal.reason), options);
        if (signal.aborted) settle(reject, signal.reason);
    });
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

// Play `url`. Exactly one of the callbacks reports how the start went:
// onSuccess, onError, or onUnsupported when the format needs the plain <audio>
// path. After a successful start the element's own 'ended' / 'error' events
// report the end of the stream, as they do for a plain source.
export async function playMse(url, onSuccess, onError, onUnsupported) {
    stopMse();
    const abort = session = new AbortController();
    const { signal } = abort;
    const audio = dom.audioPlayer;
    let started = false;
    let sourceBuffer = null;

    // Drop the previous stream now, not when this one has connected: its events
    // must not be mistaken for ours.
    audio.pause();
    audio.removeAttribute('src');
    audio.load();

    const ahead = () => {
        const { buffered } = sourceBuffer;
        return buffered.length ? buffered.end(buffered.length - 1) - audio.currentTime : 0;
    };

    const play = () => {
        const first = !started;
        started = true;
        audio.play().then(first ? onSuccess : undefined).catch((e) => {
            if (first && !signal.aborted) onError(e);
        });
    };

    try {
        const response = await fetch(getProxiedUrl(url), { signal });
        if (!response.ok || !response.body) throw new Error('HTTP ' + response.status);
        const type = mseTypeFor(response.headers.get('Content-Type'));
        if (!type || !MediaSource.isTypeSupported(type)) {
            stopMse();
            onUnsupported();
            return;
        }

        const mediaSource = new MediaSource();
        const objectUrl = URL.createObjectURL(mediaSource);
        const opened = once(mediaSource, 'sourceopen', signal);
        audio.src = objectUrl;
        try {
            await opened;
        } finally {
            URL.revokeObjectURL(objectUrl);
        }
        sourceBuffer = mediaSource.addSourceBuffer(type);

        // Ran dry: hold until there is a cushion again. The element would resume
        // on the first scrap of data and stutter on every following one.
        audio.addEventListener('waiting', () => {
            if (started && ahead() < 0.5) audio.pause();
        }, { signal });

        const reader = response.body.getReader();
        let received = 0;
        while (true) {
            const { done, value } = await reader.read().catch((e) => {
                if (signal.aborted) throw e;
                return { done: true }; // connection lost: play out what is left
            });
            if (done) break;

            try {
                const appended = once(sourceBuffer, 'updateend', signal);
                sourceBuffer.appendBuffer(value);
                await appended;
                received += value.length;
                if (!sourceBuffer.buffered.length && received > MAX_SILENT_BYTES) {
                    throw new Error('no audio frames found');
                }
            } catch (e) {
                if (signal.aborted) throw e;
                // After a start, the element's 'error' event triggers a reconnect.
                if (started) return;
                rejectedUrls.add(url);
                stopMse();
                onUnsupported();
                return;
            }

            if (audio.paused && ahead() >= PREBUFFER_S) play();

            const { buffered } = sourceBuffer;
            if (buffered.length && audio.currentTime - buffered.start(0) > MAX_BEHIND_S) {
                const removed = once(sourceBuffer, 'updateend', signal);
                sourceBuffer.remove(0, audio.currentTime - KEEP_BEHIND_S);
                await removed;
            }
            while (ahead() > MAX_AHEAD_S) {
                await sleep(500);
                signal.throwIfAborted();
            }
        }

        if (!started && ahead() <= 0) throw new Error('stream produced no audio');
        // Let the rest play; the element then fires 'ended'.
        mediaSource.endOfStream();
        if (audio.paused) play();
    } catch (e) {
        if (signal.aborted) return;
        if (started) audio.dispatchEvent(new Event('ended'));
        else onError(e);
    }
}

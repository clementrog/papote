# Papote

Dictation for the Mac. Press a shortcut, speak, and the text appears where your cursor is. Your voice is turned into text on your Mac and never uploaded.

Papote is built on [Handy](https://github.com/cjpais/Handy), the open-source speech-to-text app by CJ Pais. It is an independent fork, not affiliated with or endorsed by the Handy project. If you want the original, or Windows and Linux, get Handy.

## Install

You need a Mac with Apple silicon.

1. Download the DMG from the [releases page](../../releases), open it and drag the app to Applications
2. Open the app and pick the languages you speak
3. Allow the microphone, so it can hear you, and Accessibility, so it can type for you
4. Pick a speech model. It downloads once, then works offline
5. Hold the shortcut, talk, let go

The models are free. The app downloads them from Hugging Face, and from the Handy project's server when Hugging Face can't be reached.

## Your words

Settings › Advanced › Custom Words holds the names and terms the app should spell right. It starts empty. Whisper, Parakeet and Qwen models use the list. Cohere and Canary models can't.

## What it adds to Handy

- Live text while you talk, in the notch or a small overlay (macOS 26, once Experimental Features is on)
- Spoken punctuation and layout: "new line", "open quote", "hashtag launch"
- Filler words such as "um" and "euh" removed
- An optional pause of music, video or a browser while you dictate
- A preview window for rewritten text, when you want to check it before it is pasted

Rewriting a dictation with an AI model is off. It needs a model server or an API key of your own. Turn on Experimental Features in Settings › Advanced, then Post Processing, then fill in the provider.

## Good to know

- No automatic updates: a new version is a new download
- It keeps its settings in its own folder, so it can sit next to Handy. The downloaded models are shared with Handy and other apps that use the Hugging Face folder
- Command line, transcription hook and troubleshooting work as in [Handy's README](https://github.com/cjpais/Handy#readme), with this app's name in the paths

## Build it

See [BUILD.md](BUILD.md), and [docs/release-macos.md](docs/release-macos.md) for the DMG.

## Licence

MIT. See [LICENSE](LICENSE) and [NOTICE](NOTICE).

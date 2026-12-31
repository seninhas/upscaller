# Archivum, the library

Archivum finds pictures and videos on your PC by what they show, by what is said in them, or by
their name. It also finds files you have twice. Everything runs on your PC.

## Start

1. Unpack `archivum-…-win64.zip` into Officina's folder. It uses the same FFmpeg and models
   folder. On its own it works too; it then offers to download FFmpeg.
2. Open `archivum.exe`, go to **FOLDERS** and choose **ADD A FOLDER…**, or drop a folder on the
   window. Nothing is read before that.
3. For **Search by describing**, download its models there (504 MB, once).

Searching by name works at once. The rest gets better while Archivum looks through your files.

## Searching

- **WHAT IT SHOWS**: describe it in your own words, such as "a red boat on a lake", in many
  languages. Videos are looked at every few seconds, and a result opens at the right moment.
- **WHAT IS SAID**: words from the sound of a video. It is off at first, because writing down
  what is said takes about as long as the recordings do. Turn on **Listen to my videos too**
  under **FOLDERS**; its models are another 575 MB.
- **NAME**: the file's or folder's name.
- **FIND SIMILAR**, on a result: pictures and moments that look like it.

A result can be opened, shown in its folder, or sent on: **TO OFFICINA** (make it larger, clean
it up, convert it), **TO CUBICULUM** (edit it, bring it to life) or **TO PHONE**.

The best matches come first, but there is always a first one: if nothing fits, the results are
just the least wrong ones.

## Duplicates

**DUPLICATES** shows exact copies and pictures that look alike, side by side. Nothing is ticked at
first. What you tick goes to the Recycle Bin, never further. At least one of a group always
stays. Look-alikes can be different pictures of the same thing: look before you tick.

## What it does with your files

- It reads them, and changes nothing. The only thing that moves a file is the button under
  **DUPLICATES**.
- What it knows is in one file, `%LOCALAPPDATA%\Archivum\index.db`. Delete that and it starts over.
  Taking a folder out of the library removes what is known about it; the files stay.
- Cubiculum's `Private` folder is always left out, also inside a folder you chose.
- It doesn't recognise or name people.
- It works on the processor at low priority, and waits while Officina or Cubiculum has a job. It
  goes on where it stopped after a restart, and looks for new files every 15 minutes while the
  window is open.
- A drive that isn't plugged in is only marked as missing. What is known about it is kept.

The photos your phone backs up are in `Pictures\From phone`: add that folder to search them too.

## Command line

```
archivum-cli folders D:\Photos              # add a folder; without one it lists them (--remove takes one out)
archivum-cli setup-models                   # the models for describing (--speech: also for what is said)
archivum-cli index                          # look for what is new; Ctrl+C stops, and it goes on next time
archivum-cli find a red boat on a lake      # --in speech, --in name, --videos, --pictures, --json
archivum-cli duplicates                     # lists them; it deletes nothing
archivum-cli status
```

## The models

They are downloaded from Hugging Face at fixed versions and checked before use.

| For | Model | Size | Licence |
|---|---|---|---|
| what it shows | SigLIP 2 base (Google), as ONNX | 504 MB | Apache 2.0 |
| what is said | Whisper large-v3-turbo (OpenAI), for whisper.cpp | 574 MB | MIT |
| where there is speech | Silero VAD | 0.9 MB | MIT |

## Files

| File | Role |
|---|---|
| `src/archive/mod.rs` | the chosen folders, and what is left out |
| `src/archive/scan.rs` | looking for new files, at low priority |
| `src/archive/sight.rs` | the picture and text model |
| `src/archive/speech.rs` | writing down what is said |
| `src/archive/index.rs` | the one SQLite file |
| `src/archive/find.rs` | searching |
| `src/archive/twins.rs` | duplicates |
| `src/archive/worker.rs` | the part that runs beside the window |
| `src/bin/archivum/` | the window |
| `src/bin/archivum-cli.rs` | the command line |

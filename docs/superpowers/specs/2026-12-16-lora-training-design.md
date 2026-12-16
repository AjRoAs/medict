# LoRA training inside medict: design and plan

- **Date:** 2026-12-16
- **Status:** defaults chosen by the implementer are marked *(default)*; §7 lists what only the user can decide.
- **Relation:** Subproyecto 3 of `2026-12-10-medict-nativo-slint-design.md`. Uses the dictation store and correction
  classification of `2026-12-10-anclaje-correcciones-reproduccion-design.md`.

## 1. Goal

The user trains a LoRA adapter for their speech model from their own corrected dictations, on their computer, and
medict dictates with it. Off until asked for: every run is started and confirmed by the user.

## 2. What was checked first

| Question | Answer |
|---|---|
| Does the export fit `TrainSample`? | The content does (16 kHz mono audio, raw-space reference, language). The files do not: the export writes plaintext WAVs, and its manifest says `lang` where `transcribe-lora` reads `language`. Training builds its samples in memory instead. |
| Does `train_lora` report progress? | Yes, one `TrainStep` per sample. |
| Can `train_lora` be cancelled? | No. The child process is killed, as the transcription worker already is. No engine change is needed. |
| Does the engine check the base model of an adapter? | Only architecture and tensor names. Another quantization of the same model loads silently. medict has to check. |

### Training time, measured

Ryzen AI 7 350, CPU, 35 clips / 116 s of Spanish TTS, rank 8, default targets. Another build was running during part
of this, so the figures are on the slow side.

| Model (Q8_0) | Seconds per epoch | Per second of audio | Peak memory |
|---|---|---|---|
| canary-180m-flash | 19-22 | 0.16-0.19 | 0.5 GB |
| cohere-transcribe-2.0-nano | 132-138 | 1.1-1.2 | 1.3 GB |
| parakeet-tdt-0.6b-v3 | 154 | 1.3 | 1.6 GB |

So 4 epochs over 30 minutes of audio take about 20 minutes on canary-180m and 2.5 hours on a 0.6B model.

Ten held-out clips with canary-180m: "No duro y poecogénico" became "Nódulo hipoecogénico", and most other terms were
fixed too. This proves the pipeline works, **not** that real dictations will improve: train and held-out clips share
the three voices and most of the vocabulary.

## 3. Samples

From the reviewed dictations in the store, cut like the export (`segments`, at most 30 s), newest first:

- Only dictations **made with the model being trained**: the reference keeps that model's text style.
- A segment is **corrected** when it has recognition corrections, **clean** when it has no correction at all.
- A segment with an editorial or pipeline correction is left out: the raw text under it is not known to be right.
- Also left out: a correction cut in two by the segment limit, an empty reference, audio under 0.5 s or over 30 s (one
  bad sample would stop the whole run).
- At most as many clean segments as corrected ones, and at most 60 minutes to train and 10 to check *(default)*.
- The language is the one stored with the dictation (the one the model was told, or detected).

**Held-out set:** about one dictation in five, chosen by its id. A dictation is always on the same side, in every run,
and never split between both.

**Minimum** *(default)*: 20 corrected segments to train and 5 to check. A floor against nonsense, not a promise of
improvement.

## 4. Training run

One extra worker process (the same executable and protocol, CPU only, low priority), outside the supervisor's queue,
so dictation keeps its own worker:

1. Transcribe the held-out set with the base model and count word errors (ignoring case and punctuation, like the
   correction diff). Stored text is not reused: it may come from another backend or an earlier adapter.
2. Send the samples over the pipe and train (rank 8, 4 epochs, learning rate 1e-3) *(default)*, always from the base model.
3. Load the base model with the new adapter and count errors again.
4. Save. The adapter is switched on only if it makes **fewer errors** than the base model.

Samples travel over the pipe and stay in memory: no audio or text is written to disk, and none goes to the log.
Cancelling kills the process and removes the partial file. Quitting medict or "Delete all dictations" cancels too.

`CoreEvent::Training(TrainingStatus)` carries phase, steps and time left. A failure also raises
`NoticeCode::TrainingFailed`.

## 5. Adapters

```text
<data_dir>/adapters/<uuid>.gguf    the weights
<data_dir>/adapters/<uuid>.json    model id, base file (sha256, size, mtime), date, results, enabled
```

- At most one adapter is on per model. Switching off means going back to the base model.
- The worker loads it with the model. The base file must match by size and mtime; if the mtime differs the SHA-256 is
  compared again. On a mismatch or a load error medict loads the base model and raises `NoticeCode::AdapterNotApplied`:
  a bad adapter never stops dictation.
- "Before" is measured with the adapter in use, if any, so a new one never replaces a better one.
- A change takes effect on the next dictation (`reload_model_on_next_use`), so it never disturbs one in progress.
- The weights are **not encrypted**: the engine loads adapters by path. They hold no text or audio, but they are derived
  from patient data. They stay until deleted, also after "Delete all dictations".

## 6. Interface

A "Model training" section in Settings > Data and privacy, for the selected model when `supports_lora_training`: what is
available, Train with an in-place confirmation, progress with Cancel, and the list of adapters (errors before and
after, switch, delete).

## 7. Decisions for the user

1. **D6, still open and blocking for real use:** may the centre's dictations be used for training (GDPR, consent)? The
   confirmation says so on every run, but medict cannot answer it.
2. **Retention:** dictations are deleted after 30 days by default, so a run only learns from that window. Raising it
   keeps more patient data for longer.
3. **One adapter per model** *(default)*, or one per profile? Per profile needs enough corrections in each, and a model
   reload on every profile change.
4. **Minimums and limits** of §3.
5. **Adapters unencrypted on disk**, or a small engine change to load them from memory?

Left out of this version: continuing from an earlier adapter, GPU training, adapters per profile, training settings in the interface.

## 8. Plan

1. Protocol and worker: load with an adapter, train, low priority; `Trainer` handle with cancellation.
2. Store: training selection, shared with the export.
3. `adapters`: save, match, switch, delete; `TranscriptionManager` loads the enabled one.
4. `training`: the run, events and notices; `Core` methods.
5. Settings section and both `.po` files.
6. Tests: selection, split, adapter matching, cancellation (fault injection, no model); end-to-end with a real model
   and synthetic speech (ignored by default).

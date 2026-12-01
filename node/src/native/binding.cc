/* Audio callbacks write to bounded rings; the JS thread drains them into packets. */
#include <napi.h>
#include "pcm-mixer.h"

#include <algorithm>
#include <atomic>
#include <memory>
#include <thread>
#include <vector>

extern "C" {
#include "meeting-record-detect.h"
#include "meeting-record.h"
}

namespace {

class RingBuffer {
public:
  struct Chunk {
    std::vector<float> samples;
    uint32_t frame_count = 0;
    uint32_t channels = 0;
    double sample_rate = 0;
    uint64_t host_time_ns = 0;
    size_t dropped = 0;
  };

  explicit RingBuffer(size_t capacity)
      : buffer_(capacity), mask_(capacity - 1), packets_(1 << 12),
        packet_mask_(packets_.size() - 1) {}

  /* Realtime-safe: no allocation, no locks. */
  bool Write(const float *data, uint32_t frame_count, uint32_t channels,
             double sample_rate, uint64_t host_time_ns,
             const std::atomic<bool> *paused, bool muted) {
    const size_t count = static_cast<size_t>(frame_count) * channels;
    if (writing_.test_and_set(std::memory_order_acquire)) {
      dropped_pending_.fetch_add(count, std::memory_order_relaxed);
      return false;
    }
    if (paused && paused->load(std::memory_order_acquire)) {
      writing_.clear(std::memory_order_release);
      return false;
    }

    const size_t head = head_.load(std::memory_order_relaxed);
    const size_t tail = tail_.load(std::memory_order_acquire);
    const size_t free_space = buffer_.size() - (head - tail);
    const size_t packet_head = packet_head_.load(std::memory_order_relaxed);
    const size_t packet_tail = packet_tail_.load(std::memory_order_acquire);

    if (count == 0 || count > free_space ||
        packet_head - packet_tail >= packets_.size()) {
      dropped_pending_.fetch_add(count, std::memory_order_relaxed);
      writing_.clear(std::memory_order_release);
      return false;
    }

    for (size_t i = 0; i < count; i++) {
      buffer_[(head + i) & mask_] = muted ? 0.f : data[i];
    }
    packets_[packet_head & packet_mask_] = {
        head, count, frame_count, channels, sample_rate, host_time_ns,
        dropped_pending_.exchange(0, std::memory_order_relaxed)};
    head_.store(head + count, std::memory_order_release);
    packet_head_.store(packet_head + 1, std::memory_order_release);
    writing_.clear(std::memory_order_release);
    return true;
  }

  bool Read(Chunk &out) {
    const size_t packet_tail = packet_tail_.load(std::memory_order_relaxed);
    const size_t packet_head = packet_head_.load(std::memory_order_acquire);
    if (packet_tail == packet_head) return false;

    const Packet first = packets_[packet_tail & packet_mask_];
    size_t next_packet = packet_tail;
    size_t sample_count = 0;
    uint32_t frame_count = 0;
    while (next_packet < packet_head) {
      const Packet packet = packets_[next_packet & packet_mask_];
      if (packet.channels != first.channels || packet.sample_rate != first.sample_rate) break;
      if (next_packet != packet_tail &&
          (packet.dropped_before != 0 ||
           !IsContiguous(first, frame_count, packet))) {
        break;
      }
      sample_count += packet.sample_count;
      frame_count += packet.frame_count;
      next_packet++;
    }

    out.samples.resize(sample_count);
    for (size_t i = 0; i < sample_count; i++) {
      out.samples[i] = buffer_[(first.sample_start + i) & mask_];
    }
    out.frame_count = frame_count;
    out.channels = first.channels;
    out.sample_rate = first.sample_rate;
    out.host_time_ns = first.host_time_ns;
    out.dropped = first.dropped_before;

    tail_.store(first.sample_start + sample_count, std::memory_order_release);
    packet_tail_.store(next_packet, std::memory_order_release);
    return true;
  }

  bool HasData() const {
    return packet_tail_.load(std::memory_order_acquire) !=
           packet_head_.load(std::memory_order_acquire);
  }

  void Clear() {
    while (writing_.test_and_set(std::memory_order_acquire)) {
      std::this_thread::yield();
    }
    tail_.store(head_.load(std::memory_order_acquire), std::memory_order_release);
    packet_tail_.store(packet_head_.load(std::memory_order_acquire),
                       std::memory_order_release);
    dropped_pending_.store(0, std::memory_order_relaxed);
    writing_.clear(std::memory_order_release);
  }

private:
  struct Packet {
    size_t sample_start = 0;
    size_t sample_count = 0;
    uint32_t frame_count = 0;
    uint32_t channels = 0;
    double sample_rate = 0;
    uint64_t host_time_ns = 0;
    size_t dropped_before = 0;
  };

  static bool IsContiguous(const Packet &first, uint32_t preceding_frames,
                           const Packet &next) {
    if (first.host_time_ns == 0 || next.host_time_ns == 0 ||
        first.sample_rate <= 0) {
      return true;
    }
    const auto elapsed = static_cast<uint64_t>(
        static_cast<long double>(preceding_frames) * 1000000000.0L /
            first.sample_rate +
        0.5L);
    const uint64_t expected = first.host_time_ns + elapsed;
    const uint64_t distance = expected > next.host_time_ns
                                  ? expected - next.host_time_ns
                                  : next.host_time_ns - expected;
    return distance <= 2000000; /* Tolerate 2 ms of callback-clock jitter. */
  }

  std::vector<float> buffer_;
  size_t mask_;
  std::vector<Packet> packets_;
  size_t packet_mask_;
  std::atomic<size_t> head_{0};
  std::atomic<size_t> tail_{0};
  std::atomic<size_t> packet_head_{0};
  std::atomic<size_t> packet_tail_{0};
  std::atomic<size_t> dropped_pending_{0};
  std::atomic_flag writing_ = ATOMIC_FLAG_INIT;
};

struct CaptureContext;

struct TrackContext {
  TrackContext(CaptureContext *capture, bool microphone)
      : capture(capture), microphone(microphone) {}

  RingBuffer ring{1 << 20}; /* ~10s of mono 48k */
  Napi::ThreadSafeFunction tsfn;
  Napi::FunctionReference callback;
  std::atomic<double> sample_rate{0};
  std::atomic<uint32_t> channels{0};
  std::atomic<bool> active{false};
  std::atomic<bool> muted{false};
  std::atomic<bool> delivery_enabled{false};
  std::atomic<bool> wake_pending{false};
  CaptureContext *capture = nullptr;
  bool microphone = false;
};

struct CaptureContext {
  CaptureContext(uint32_t pid, bool include_microphone)
      : id(next_id.fetch_add(1, std::memory_order_relaxed)),
        pid(pid),
        system_audio(this, false) {
    if (include_microphone) {
      microphone = std::make_unique<TrackContext>(this, true);
    }
  }

  static std::atomic<uint64_t> next_id;
  uint64_t id;
  const uint32_t pid;
  TrackContext system_audio;
  std::unique_ptr<TrackContext> microphone;
  Napi::ThreadSafeFunction events;
  std::atomic<bool> paused{false};
};

std::atomic<uint64_t> CaptureContext::next_id{1};

std::unique_ptr<CaptureContext> g_capture;

TrackContext *CurrentTrack(bool microphone) {
  if (!g_capture) return nullptr;
  return microphone ? g_capture->microphone.get() : &g_capture->system_audio;
}

void ScheduleTrackWake(TrackContext *track);

void ReleaseCapture() {
  if (!g_capture) return;
  g_capture->system_audio.active.store(false, std::memory_order_release);
  g_capture->system_audio.delivery_enabled.store(false, std::memory_order_release);
  g_capture->system_audio.tsfn.Release();
  if (g_capture->microphone) {
    g_capture->microphone->active.store(false, std::memory_order_release);
    g_capture->microphone->delivery_enabled.store(false, std::memory_order_release);
    g_capture->microphone->tsfn.Release();
  }
  g_capture->events.Release();
  g_capture.reset();
}

void OnAudio(const float *frames, uint32_t frame_count, uint32_t channels,
             double sample_rate, uint64_t host_time_ns, void *user_data) {
  auto *track = static_cast<TrackContext *>(user_data);
  if (!track || !track->active.load(std::memory_order_relaxed) ||
      track->capture->paused.load(std::memory_order_relaxed)) {
    return;
  }

  track->sample_rate.store(sample_rate, std::memory_order_relaxed);
  track->channels.store(channels, std::memory_order_relaxed);
  track->ring.Write(frames, frame_count, channels, sample_rate, host_time_ns,
                    &track->capture->paused,
                    track->muted.load(std::memory_order_acquire));

  if (track->delivery_enabled.load(std::memory_order_acquire) &&
      track->ring.HasData()) {
    ScheduleTrackWake(track);
  }
}

void DeliverChunk(Napi::Env env, Napi::Function callback, const RingBuffer::Chunk &chunk) {
  Napi::Object info = Napi::Object::New(env);
  info.Set("sampleRate", chunk.sample_rate);
  info.Set("channels", chunk.channels);
  info.Set("frameCount", chunk.frame_count);
  info.Set("hostTimeNs", Napi::BigInt::New(env, chunk.host_time_ns));
  info.Set("dropped", static_cast<double>(chunk.dropped));
  callback.Call({Napi::Buffer<float>::Copy(env, chunk.samples.data(), chunk.samples.size()), info});
}

void ScheduleTrackWake(TrackContext *track) {
  if (!track || !track->active.load(std::memory_order_acquire) ||
      !track->delivery_enabled.load(std::memory_order_acquire)) {
    return;
  }
  bool expected = false;
  if (!track->wake_pending.compare_exchange_strong(expected, true,
                                                   std::memory_order_acq_rel)) {
    return;
  }
  const bool microphone = track->microphone;
  const uint64_t capture_id = track->capture->id;
  const napi_status status = track->tsfn.NonBlockingCall(
      [microphone, capture_id](Napi::Env env, Napi::Function callback) {
    if (!g_capture || g_capture->id != capture_id) return;
    TrackContext *track = CurrentTrack(microphone);
    if (!track) return;
    track->wake_pending.store(false, std::memory_order_release);
    if (!track->delivery_enabled.load(std::memory_order_acquire)) return;

    RingBuffer::Chunk chunk;
    if (track->ring.Read(chunk)) {
      DeliverChunk(env, callback, chunk);
    }
    if (track->ring.HasData()) ScheduleTrackWake(track);
  });
  if (status != napi_ok) {
    track->wake_pending.store(false, std::memory_order_release);
  }
}

Napi::Object CaptureTargetToJS(Napi::Env env, mrec_capture_scope scope, uint32_t pid) {
  Napi::Object out = Napi::Object::New(env);
  out.Set("type", scope == MREC_CAPTURE_SCOPE_SYSTEM ? "system" : "process");
  if (scope == MREC_CAPTURE_SCOPE_PROCESS) out.Set("pid", pid);
  return out;
}

Napi::Object CaptureInfoToJS(Napi::Env env, const mrec_capture_info &info, uint32_t pid) {
  Napi::Object out = Napi::Object::New(env);
  out.Set("requestedTarget", CaptureTargetToJS(env, info.requested_scope, pid));
  out.Set("actualTarget", CaptureTargetToJS(env, info.actual_scope, pid));
  out.Set("volumeDependent", info.volume_dependent != 0);
  out.Set("includesRecorderAudio", info.includes_recorder != 0);
  if (info.reason == MREC_CAPTURE_COMPATIBILITY_FALLBACK) {
    Napi::Object fallback = Napi::Object::New(env);
    fallback.Set("reason", "process-capture-incompatible");
    if (info.app_id[0]) fallback.Set("appId", info.app_id);
    out.Set("fallback", fallback);
  }
  return out;
}

Napi::Object TrackEventToJS(Napi::Env env, const mrec_track_event *event, uint32_t pid) {
  static const char *kTypes[] = {"interrupted", "resumed", "devicechange", "degraded", "capturechange"};
  static const char *kReasons[] = {"unknown",        "device-removed", "device-changed",
                                   "format-changed", "app-exited",     "service-reset"};
  const int type = static_cast<int>(event->type);
  const int reason = static_cast<int>(event->reason);
  Napi::Object out = Napi::Object::New(env);
  out.Set("track", event->track == MREC_TRACK_MICROPHONE ? "microphone" : "systemAudio");
  out.Set("type", kTypes[type]);
  out.Set("reason", (reason >= 0 && reason <= 5) ? kReasons[reason] : "unknown");
  out.Set("deviceName", event->device_name);
  out.Set("message", event->message);
  if (event->type == MREC_TRACK_CAPTURE_CHANGED)
    out.Set("captureInfo", CaptureInfoToJS(env, event->capture_info, pid));
  return out;
}

/* Native threads publish track events one at a time; JS receives them in order. */
void OnTrackEvent(const mrec_track_event *event, void *user_data) {
  auto *capture = static_cast<CaptureContext *>(user_data);
  if (!capture || !event) return;
  if (event->track != MREC_TRACK_SYSTEM_AUDIO && event->track != MREC_TRACK_MICROPHONE) return;
  if (event->type < MREC_TRACK_INTERRUPTED || event->type > MREC_TRACK_CAPTURE_CHANGED) return;
  auto *copy = new mrec_track_event(*event);
  const uint64_t capture_id = capture->id;
  const napi_status status = capture->events.NonBlockingCall(
      copy, [capture_id](Napi::Env env, Napi::Function callback, mrec_track_event *e) {
        std::unique_ptr<mrec_track_event> owned(e);
        if (!g_capture || g_capture->id != capture_id) return;
        callback.Call({TrackEventToJS(env, owned.get(), g_capture->pid)});
      });
  if (status != napi_ok) delete copy;
}

/* mrec_start can block for seconds while the permission grant is undetermined. */
class StartWorker : public Napi::AsyncWorker {
public:
  StartWorker(Napi::Env env, uint32_t pid, bool system_wide,
              bool mono, int32_t microphone, bool allow_system_fallback)
      : Napi::AsyncWorker(env), deferred_(Napi::Promise::Deferred::New(env)),
        pid_(pid), system_wide_(system_wide), mono_(mono),
        microphone_(microphone), allow_system_fallback_(allow_system_fallback) {}

  Napi::Promise Promise() { return deferred_.Promise(); }

  void Execute() override {
    mrec_config cfg;
    mrec_config_defaults(&cfg);
    cfg.mono = mono_ ? 1 : 0;
    if (system_wide_) {
      cfg.global_mixdown = 1;
    } else {
      cfg.pids = &pid_;
      cfg.pid_count = 1;
    }
    if (allow_system_fallback_) cfg.global_mixdown |= MREC_CAPTURE_ALLOW_SYSTEM_FALLBACK;
    status_ = mrec_start_tracks_raw(
        cfg.pids, cfg.pid_count, cfg.global_mixdown, cfg.mono,
        cfg.mute_captured_output,
        microphone_, OnAudio,
        &g_capture->system_audio, microphone_ ? OnAudio : nullptr,
        microphone_ ? g_capture->microphone.get() : nullptr, OnTrackEvent, g_capture.get());
    if (status_ != MREC_OK) error_ = mrec_last_error();
  }

  void OnOK() override {
    Napi::Env env = Env();
    if (status_ != MREC_OK) {
      Napi::Error err = Napi::Error::New(env, error_);
      err.Set("code", Napi::Number::New(env, status_));
      ReleaseCapture();
      deferred_.Reject(err.Value());
      return;
    }
    double rate = 0;
    uint32_t channels = 0;
    const mrec_status format_status = mrec_current_format(&rate, &channels);
    if (format_status != MREC_OK) {
      Napi::Error err = Napi::Error::New(env, mrec_last_error());
      err.Set("code", Napi::Number::New(env, format_status));
      mrec_stop();
      ReleaseCapture();
      deferred_.Reject(err.Value());
      return;
    }

    Napi::Object system_audio = Napi::Object::New(env);
    system_audio.Set("sampleRate", rate);
    system_audio.Set("channels", channels);

    Napi::Object result = Napi::Object::New(env);
    result.Set("systemAudio", system_audio);
    mrec_capture_info capture_info{};
    const int32_t capture_info_status = mrec_current_capture_info(&capture_info);
    if (capture_info_status != MREC_OK) {
      Napi::Error err = Napi::Error::New(env, "capture started without capture info");
      err.Set("code", Napi::Number::New(env, capture_info_status));
      mrec_stop();
      ReleaseCapture();
      deferred_.Reject(err.Value());
      return;
    }
    result.Set("captureInfo", CaptureInfoToJS(env, capture_info, pid_));
    if (microphone_) {
      double microphone_rate = 0;
      uint32_t microphone_channels = 0;
      const mrec_status microphone_format_status =
          mrec_current_microphone_format(&microphone_rate, &microphone_channels);
      if (microphone_format_status != MREC_OK) {
        Napi::Error err = Napi::Error::New(env, mrec_last_error());
        err.Set("code", Napi::Number::New(env, microphone_format_status));
        mrec_stop();
        ReleaseCapture();
        deferred_.Reject(err.Value());
        return;
      }
      char device_name[256] = "";
      mrec_current_microphone_name(device_name, sizeof device_name);
      Napi::Object microphone = Napi::Object::New(env);
      microphone.Set("sampleRate", microphone_rate);
      microphone.Set("channels", microphone_channels);
      microphone.Set("deviceName", device_name);
      result.Set("microphone", microphone);
    }
    deferred_.Resolve(result);

    /* Hold early audio in the rings until the start promise resolves. */
    if (g_capture) {
      g_capture->system_audio.delivery_enabled.store(true, std::memory_order_release);
      ScheduleTrackWake(&g_capture->system_audio);
      if (g_capture->microphone) {
        g_capture->microphone->delivery_enabled.store(true, std::memory_order_release);
        ScheduleTrackWake(g_capture->microphone.get());
      }
    }
  }

private:
  Napi::Promise::Deferred deferred_;
  uint32_t pid_;
  bool system_wide_;
  bool mono_;
  int32_t microphone_;
  bool allow_system_fallback_;
  int32_t status_ = MREC_OK;
  std::string error_;
};

Napi::Object MeetingToJS(Napi::Env env, const mrec_meeting *m) {
  Napi::Object out = Napi::Object::New(env);
  out.Set("platform", Napi::String::New(env, mrec_platform_id(m->platform)));
  out.Set("pid", Napi::Number::New(env, m->pid));
  out.Set("appName", Napi::String::New(env, m->app_name));
  out.Set("title", Napi::String::New(env, m->title));
  out.Set("url", Napi::String::New(env, m->url));
  out.Set("isUsingMic", Napi::Boolean::New(env, m->is_using_mic != 0));
  out.Set("isPlayingAudio", Napi::Boolean::New(env, m->is_playing_audio != 0));
  out.Set("confidence", Napi::Number::New(env, m->confidence));
  out.Set("shouldRecord", Napi::Boolean::New(env, m->should_record != 0));
  return out;
}

Napi::ThreadSafeFunction g_meeting_tsfn;
std::atomic<bool> g_watching{false};
std::atomic<uint64_t> g_watch_generation{0};

/* Runs on the library's serial queue, so allocation is allowed. */
void OnMeeting(const mrec_meeting *meeting, mrec_event event, void *user_data) {
  if (!g_watching.load(std::memory_order_relaxed)) return;
  const uint64_t generation =
      g_watch_generation.load(std::memory_order_acquire);
  auto *copy = new mrec_meeting(*meeting);
  const int32_t kind = event;

  const napi_status status = g_meeting_tsfn.NonBlockingCall(
      copy, [kind, generation](Napi::Env env, Napi::Function callback,
                              mrec_meeting *m) {
        std::unique_ptr<mrec_meeting> owned(m);
        if (!g_watching.load(std::memory_order_acquire) ||
            g_watch_generation.load(std::memory_order_acquire) != generation) {
          return;
        }
        static const char *kNames[] = {"started", "updated", "ended"};
        const char *name = (kind >= 0 && kind <= 2) ? kNames[kind] : "updated";
        callback.Call({Napi::String::New(env, name), MeetingToJS(env, owned.get())});
      });
  if (status != napi_ok) delete copy;
}

Napi::Value AudioPermissionStatus(const Napi::CallbackInfo &info) {
  static const char *kNames[] = {"unknown", "granted", "denied"};
  const int status = mrec_audio_permission_status();
  return Napi::String::New(info.Env(),
                           (status >= 0 && status <= 2) ? kNames[status] : "unknown");
}

Napi::Value RequestAudioPermission(const Napi::CallbackInfo &info) {
  return Napi::Number::New(info.Env(), mrec_request_audio_permission());
}

Napi::Value MicrophonePermissionStatus(const Napi::CallbackInfo &info) {
  static const char *kNames[] = {"unknown", "granted", "denied"};
  const int status = mrec_microphone_permission_status();
  return Napi::String::New(info.Env(),
                           (status >= 0 && status <= 2) ? kNames[status] : "unknown");
}

Napi::Value RequestMicrophonePermission(const Napi::CallbackInfo &info) {
  return Napi::Number::New(info.Env(), mrec_request_microphone_permission());
}

Napi::Value AccessibilityPermissionStatus(const Napi::CallbackInfo &info) {
  static const char *kNames[] = {"unknown", "granted", "denied"};
  const int status = mrec_accessibility_permission_status();
  return Napi::String::New(info.Env(),
                           (status >= 0 && status <= 2) ? kNames[status] : "unknown");
}

Napi::Value RequestAccessibilityPermission(const Napi::CallbackInfo &info) {
  return Napi::Number::New(info.Env(), mrec_request_accessibility_permission());
}

/* A scan reads window titles and URLs over IPC, so it runs off the JS thread. */
class ScanWorker : public Napi::AsyncWorker {
public:
  explicit ScanWorker(Napi::Env env)
      : Napi::AsyncWorker(env), deferred_(Napi::Promise::Deferred::New(env)) {}

  Napi::Promise Promise() { return deferred_.Promise(); }

  void Execute() override {
    do {
      status_ = mrec_scan(meetings_.data(), meetings_.size(), &count_);
      if (status_ == MREC_ERR_BUFFER_TOO_SMALL) meetings_.resize(meetings_.size() * 2);
    } while (status_ == MREC_ERR_BUFFER_TOO_SMALL);
  }

  void OnOK() override {
    Napi::Env env = Env();
    if (status_ != MREC_OK) {
      Napi::Error error = Napi::Error::New(env, "failed to scan meetings");
      error.Set("code", Napi::Number::New(env, status_));
      deferred_.Reject(error.Value());
      return;
    }
    Napi::Array out = Napi::Array::New(env, count_);
    for (size_t i = 0; i < count_; i++) out.Set(i, MeetingToJS(env, &meetings_[i]));
    deferred_.Resolve(out);
  }

private:
  Napi::Promise::Deferred deferred_;
  std::vector<mrec_meeting> meetings_{16};
  mrec_status status_ = MREC_OK;
  size_t count_ = 0;
};

Napi::Value Scan(const Napi::CallbackInfo &info) {
  auto *worker = new ScanWorker(info.Env());
  Napi::Promise promise = worker->Promise();
  worker->Queue();
  return promise;
}

Napi::Value WatchStart(const Napi::CallbackInfo &info) {
  Napi::Env env = info.Env();
  if (g_watching.load()) return Napi::Number::New(env, MREC_ERR_ALREADY_RUNNING);
  if (info.Length() == 0 || !info[0].IsFunction()) {
    Napi::TypeError::New(env, "meeting callback is required")
        .ThrowAsJavaScriptException();
    return env.Undefined();
  }

  g_watch_generation.fetch_add(1, std::memory_order_acq_rel);
  g_meeting_tsfn = Napi::ThreadSafeFunction::New(
      env, info[0].As<Napi::Function>(), "mrec-meetings", 0, 1);
  g_watching.store(true);

  const int32_t status = mrec_watch_start(OnMeeting, nullptr);
  if (status != MREC_OK) {
    g_watching.store(false);
    g_watch_generation.fetch_add(1, std::memory_order_acq_rel);
    g_meeting_tsfn.Release();
  }
  return Napi::Number::New(env, status);
}

Napi::Value WatchStop(const Napi::CallbackInfo &info) {
  const bool was_watching = g_watching.exchange(false);
  g_watch_generation.fetch_add(1, std::memory_order_acq_rel);
  const int32_t status = mrec_watch_stop();
  if (was_watching) g_meeting_tsfn.Release();
  return Napi::Number::New(info.Env(), status);
}

Napi::Value IsWatching(const Napi::CallbackInfo &info) {
  return Napi::Boolean::New(info.Env(), mrec_is_watching() != 0);
}

Napi::Value CaptureStart(const Napi::CallbackInfo &info) {
  Napi::Env env = info.Env();
  Napi::Object opts = info[0].As<Napi::Object>();
  Napi::Function on_system_audio = info[1].As<Napi::Function>();

  const bool have_pid = opts.Has("pid") && opts.Get("pid").IsNumber();
  const uint32_t pid = have_pid ? opts.Get("pid").As<Napi::Number>().Uint32Value() : 0;
  const bool system_wide =
      opts.Has("systemWide") && opts.Get("systemWide").ToBoolean().Value();
  if ((have_pid && pid == 0) || have_pid == system_wide) {
    Napi::TypeError::New(env, "provide exactly one capture target: pid or systemWide")
        .ThrowAsJavaScriptException();
    return env.Undefined();
  }

  if (g_capture || mrec_is_running()) {
    Napi::Error err = Napi::Error::New(env, "capture already running");
    err.Set("code", Napi::Number::New(env, MREC_ERR_ALREADY_RUNNING));
    err.ThrowAsJavaScriptException();
    return env.Undefined();
  }

  const bool mono = !opts.Has("mono") || opts.Get("mono").ToBoolean().Value();
  const int32_t microphone = opts.Has("microphone")
      ? opts.Get("microphone").As<Napi::Number>().Int32Value() : MREC_MICROPHONE_NONE;
  if (microphone && (info.Length() < 3 || !info[2].IsFunction())) {
    Napi::TypeError::New(env, "microphone callback is required").ThrowAsJavaScriptException();
    return env.Undefined();
  }
  if (info.Length() < 4 || !info[3].IsFunction()) {
    Napi::TypeError::New(env, "track event callback is required").ThrowAsJavaScriptException();
    return env.Undefined();
  }

  g_capture = std::make_unique<CaptureContext>(pid, microphone);
  g_capture->system_audio.muted.store(opts.Get("systemAudioMuted").ToBoolean().Value());
  g_capture->system_audio.tsfn = Napi::ThreadSafeFunction::New(
      env, on_system_audio, "mrec-system-audio", 1, 1);
  g_capture->system_audio.callback = Napi::Persistent(on_system_audio);
  g_capture->system_audio.active.store(true);
  if (microphone) {
    g_capture->microphone->muted.store(opts.Get("microphoneMuted").ToBoolean().Value());
    g_capture->microphone->tsfn = Napi::ThreadSafeFunction::New(
        env, info[2].As<Napi::Function>(), "mrec-microphone", 1, 1);
    g_capture->microphone->callback = Napi::Persistent(info[2].As<Napi::Function>());
    g_capture->microphone->active.store(true);
  }
  g_capture->events = Napi::ThreadSafeFunction::New(env, info[3].As<Napi::Function>(),
                                                    "mrec-track-events", 0, 1);

  auto *worker =
      new StartWorker(env, pid, system_wide, mono, microphone,
          !opts.Has("allowSystemAudioFallback") || opts.Get("allowSystemAudioFallback").ToBoolean().Value());
  Napi::Promise promise = worker->Promise();
  worker->Queue();
  return promise;
}

/* Stop HAL/WASAPI off the JS thread. Final callbacks still write into the rings. */
class StopWorker : public Napi::AsyncWorker {
public:
  explicit StopWorker(Napi::Env env)
      : Napi::AsyncWorker(env), deferred_(Napi::Promise::Deferred::New(env)) {}
  Napi::Promise Promise() { return deferred_.Promise(); }
  void Execute() override { status_ = mrec_stop(); }
  void OnOK() override {
    if (g_capture) {
      DrainTail(&g_capture->system_audio);
      if (g_capture->microphone) DrainTail(g_capture->microphone.get());
      ReleaseCapture();
    }
    if (status_ != MREC_OK && status_ != MREC_ERR_NOT_RUNNING) {
      Napi::Error error = Napi::Error::New(Env(), "could not stop capture");
      error.Set("code", Napi::Number::New(Env(), status_));
      deferred_.Reject(error.Value());
    } else {
      deferred_.Resolve(Env().Undefined());
    }
  }
private:
  void DrainTail(TrackContext *track) {
    RingBuffer::Chunk chunk;
    while (track->ring.Read(chunk)) DeliverChunk(Env(), track->callback.Value(), chunk);
  }
  Napi::Promise::Deferred deferred_;
  int32_t status_ = MREC_OK;
};

Napi::Value CaptureStop(const Napi::CallbackInfo &info) {
  auto *worker = new StopWorker(info.Env());
  Napi::Promise promise = worker->Promise();
  worker->Queue();
  return promise;
}

Napi::Value CapturePause(const Napi::CallbackInfo &info) {
  if (!g_capture || !mrec_is_running()) {
    Napi::Error::New(info.Env(), "capture is not running").ThrowAsJavaScriptException();
    return info.Env().Undefined();
  }
  g_capture->paused.store(true, std::memory_order_release);
  g_capture->system_audio.ring.Clear();
  if (g_capture->microphone) g_capture->microphone->ring.Clear();
  return info.Env().Undefined();
}

Napi::Value CaptureResume(const Napi::CallbackInfo &info) {
  if (!g_capture || !mrec_is_running()) {
    Napi::Error::New(info.Env(), "capture is not running").ThrowAsJavaScriptException();
    return info.Env().Undefined();
  }
  g_capture->system_audio.ring.Clear();
  if (g_capture->microphone) g_capture->microphone->ring.Clear();
  g_capture->paused.store(false, std::memory_order_release);
  return info.Env().Undefined();
}

Napi::Value CaptureSetConsumerReady(const Napi::CallbackInfo &info) {
  if (!g_capture || info.Length() < 2) return info.Env().Undefined();
  const bool microphone = info[0].ToBoolean().Value();
  const bool ready = info[1].ToBoolean().Value();
  TrackContext *track = CurrentTrack(microphone);
  if (!track) return info.Env().Undefined();
  track->delivery_enabled.store(ready, std::memory_order_release);
  if (ready && track->ring.HasData()) ScheduleTrackWake(track);
  return info.Env().Undefined();
}

Napi::Value CaptureSetTrackMuted(const Napi::CallbackInfo &info) {
  if (auto *track = CurrentTrack(info[0].ToBoolean().Value())) {
    track->muted.store(info[1].ToBoolean().Value(), std::memory_order_release);
  }
  return info.Env().Undefined();
}

Napi::Value IsRunning(const Napi::CallbackInfo &info) {
  return Napi::Boolean::New(info.Env(), g_capture != nullptr || mrec_is_running() != 0);
}

Napi::Value LastError(const Napi::CallbackInfo &info) {
  return Napi::String::New(info.Env(), mrec_last_error());
}

Napi::Value ToProcessArray(Napi::Env env,
                           mrec_status (*list)(mrec_process *, size_t, size_t *)) {
  std::vector<mrec_process> procs(256);
  size_t count = 0;
  mrec_status status;
  do {
    status = list(procs.data(), procs.size(), &count);
    if (status == MREC_ERR_BUFFER_TOO_SMALL) procs.resize(procs.size() * 2);
  } while (status == MREC_ERR_BUFFER_TOO_SMALL);
  if (status != MREC_OK) {
    Napi::Error error = Napi::Error::New(env, "failed to enumerate audio sources");
    error.Set("code", Napi::Number::New(env, status));
    error.ThrowAsJavaScriptException();
    return Napi::Object::New(env);
  }
  const size_t process_count = std::min(count, procs.size());
  Napi::Array out = Napi::Array::New(env, process_count);
  for (size_t i = 0; i < process_count; i++) {
    Napi::Object p = Napi::Object::New(env);
    p.Set("pid", Napi::Number::New(env, procs[i].pid));
    p.Set("name", Napi::String::New(env, procs[i].name));
    p.Set("bundleId", Napi::String::New(env, procs[i].bundle_id));
    p.Set("isPlayingAudio", Napi::Boolean::New(env, procs[i].is_running_output != 0));
    p.Set("isUsingMic", Napi::Boolean::New(env, procs[i].is_running_input != 0));
    out.Set(i, p);
  }
  return out;
}

Napi::Value ListAudioProcesses(const Napi::CallbackInfo &info) {
  return ToProcessArray(info.Env(), mrec_list_audio_processes);
}

Napi::Value ListAudioApps(const Napi::CallbackInfo &info) {
  return ToProcessArray(info.Env(), mrec_list_audio_apps);
}

} // namespace

Napi::Object Init(Napi::Env env, Napi::Object exports) {
  NativePcmMixer::Register(env, exports);
  exports.Set("audioPermissionStatus", Napi::Function::New(env, AudioPermissionStatus));
  exports.Set("requestAudioPermission", Napi::Function::New(env, RequestAudioPermission));
  exports.Set("microphonePermissionStatus",
              Napi::Function::New(env, MicrophonePermissionStatus));
  exports.Set("requestMicrophonePermission",
              Napi::Function::New(env, RequestMicrophonePermission));
  exports.Set("accessibilityPermissionStatus",
              Napi::Function::New(env, AccessibilityPermissionStatus));
  exports.Set("requestAccessibilityPermission",
              Napi::Function::New(env, RequestAccessibilityPermission));

  exports.Set("scan", Napi::Function::New(env, Scan));
  exports.Set("watchStart", Napi::Function::New(env, WatchStart));
  exports.Set("watchStop", Napi::Function::New(env, WatchStop));
  exports.Set("isWatching", Napi::Function::New(env, IsWatching));

  exports.Set("captureStart", Napi::Function::New(env, CaptureStart));
  exports.Set("captureStop", Napi::Function::New(env, CaptureStop));
  exports.Set("capturePause", Napi::Function::New(env, CapturePause));
  exports.Set("captureResume", Napi::Function::New(env, CaptureResume));
  exports.Set("captureSetTrackMuted", Napi::Function::New(env, CaptureSetTrackMuted));
  exports.Set("captureSetConsumerReady",
              Napi::Function::New(env, CaptureSetConsumerReady));
  exports.Set("isRunning", Napi::Function::New(env, IsRunning));
  exports.Set("lastError", Napi::Function::New(env, LastError));
  exports.Set("listAudioProcesses", Napi::Function::New(env, ListAudioProcesses));
  exports.Set("listAudioApps", Napi::Function::New(env, ListAudioApps));
  return exports;
}

NODE_API_MODULE(meeting_record, Init)

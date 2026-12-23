// uc-tgcall: one Telegram voice call, for uc-telegram (Telegram's tgcalls
// engine over the system tg_owt; sound through PulseAudio / PipeWire).
//
//   uc-tgcall --versions   → {"versions":[...],"max_layer":N}
//   uc-tgcall              → a call; JSON lines on stdin / stdout:
// in:  first {"version","outgoing","key"(base64, 256 bytes),"p2p","max_layer",
//             "custom","servers":[{"id","ip","ipv6","port","type":"reflector",
//             "peer_tag"(base64),"tcp"} | {"id","ip","ipv6","port","type":"webrtc",
//             "username","password","stun","turn"}]}
//      ("input"/"output": PulseAudio device names, "" = default),
//      then {"signal":base64} (from the other side), {"mute":bool},
//      {"deaf":bool} (hear nothing), {"input":dev,"output":dev}, {"stop":true}
// out: {"signal":base64} (to send), {"state":"waiting|connected|reconnecting|failed|ended"},
//      {"bars":n}, {"speaking":"me"|"them","on":bool}, {"their_mic_off":bool},
//      {"error":text},
//      {"video_them":path,"video_me":path} (frame files, see FrameFile),
//      {"their_video":"active|paused|inactive"}, {"my_video":"camera|screen|test|off"}
// video in: {"camera":bool}, {"screen":bool} (PipeWire, the desktop asks
//      what to share), {"test_video":bool} (a moving chessboard, for tests)
// Stops when told to, or when stdin closes.

#include "FakeAudioDeviceModule.h"
#include "../../common/voice.h"
#include "Instance.h"
#include "StaticThreads.h"
#include "VideoCaptureInterface.h"
#include "api/video/i420_buffer.h"
#include "api/video/video_frame.h"
#include "api/video/video_sink_interface.h"
#include "InstanceImpl.h"
#include "third-party/json11.hpp"
#include "v2/InstanceV2Impl.h"
#include "v2/InstanceV2ReferenceImpl.h"

#include <pulse/error.h>
#include <pulse/simple.h>

#include <fcntl.h>
#include <sys/mman.h>
#include <unistd.h>

#include <array>
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdio>
#include <cstring>
#include <iostream>
#include <mutex>
#include <set>
#include <string>
#include <thread>
#include <vector>

namespace {

const auto kRegistered = tgcalls::Register<tgcalls::InstanceImpl>()
    && tgcalls::Register<tgcalls::InstanceV2Impl>()
    && tgcalls::Register<tgcalls::InstanceV2ReferenceImpl>();

std::mutex out_mu;

void emit(const json11::Json &j) {
    std::lock_guard<std::mutex> l(out_mu);
    std::string s = j.dump();
    s += '\n';
    fwrite(s.data(), 1, s.size(), stdout);
    fflush(stdout);
}

const char kB64[] = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

std::string b64(const uint8_t *p, size_t n) {
    std::string o;
    o.reserve((n + 2) / 3 * 4);
    for (size_t i = 0; i < n; i += 3) {
        uint32_t v = p[i] << 16 | (i + 1 < n ? p[i + 1] << 8 : 0) | (i + 2 < n ? p[i + 2] : 0);
        o += kB64[v >> 18 & 63];
        o += kB64[v >> 12 & 63];
        o += i + 1 < n ? kB64[v >> 6 & 63] : '=';
        o += i + 2 < n ? kB64[v & 63] : '=';
    }
    return o;
}

std::vector<uint8_t> unb64(const std::string &s) {
    std::vector<uint8_t> o;
    uint32_t v = 0;
    int bits = 0;
    for (char c : s) {
        const char *at = (c == '-') ? strchr(kB64, '+') : (c == '_') ? strchr(kB64, '/') : strchr(kB64, c);
        if (!c || !at) continue;
        v = v << 6 | uint32_t(at - kB64);
        bits += 6;
        if (bits >= 8) {
            bits -= 8;
            o.push_back(uint8_t(v >> bits));
        }
    }
    return o;
}

std::string hex(const std::vector<uint8_t> &v) {
    static const char d[] = "0123456789abcdef";
    std::string o;
    for (uint8_t b : v) {
        o += d[b >> 4];
        o += d[b & 15];
    }
    return o;
}

// ---- sound: PulseAudio simple API (PipeWire serves it) ----

// the devices ("" = default); a change bumps dev_gen and the streams reopen
std::mutex dev_mu;
std::string in_dev, out_dev;
std::atomic<int> dev_gen{0};
std::atomic<bool> deaf{false};
// cleans our microphone
Voice *voice = nullptr;

long long now_ms() {
    return std::chrono::duration_cast<std::chrono::milliseconds>(std::chrono::steady_clock::now().time_since_epoch()).count();
}

bool loud(const int16_t *p, size_t n, size_t step) {
    long long sum = 0;
    size_t k = 0;
    for (size_t i = 0; i < n; i += step, k++) sum += p[i] < 0 ? -p[i] : p[i];
    return k && sum / (long long)k > 600;
}

// "speaking" for one side: heard within 400 ms, reported on change
struct Talk {
    const char *who;
    std::atomic<long long> loud_at{0};
    bool shown = false;
    void check(long long now) {
        bool on = now - loud_at.load() < 400;
        if (on != shown) {
            shown = on;
            emit(json11::Json::object{{"speaking", who}, {"on", on}});
        }
    }
};
Talk me_talk{"me"}, them_talk{"them"};

pa_simple *open_pulse(pa_stream_direction_t dir) {
    pa_sample_spec spec{PA_SAMPLE_S16LE, 48000, 1};
    pa_buffer_attr attr;
    attr.maxlength = uint32_t(-1);
    attr.prebuf = uint32_t(-1);
    attr.minreq = uint32_t(-1);
    // ~60 ms out, 10 ms pieces in: short enough for talking
    attr.tlength = 48000 * 2 * 60 / 1000;
    attr.fragsize = 48000 * 2 * 10 / 1000;
    int err = 0;
    std::string dev;
    {
        std::lock_guard<std::mutex> l(dev_mu);
        dev = dir == PA_STREAM_PLAYBACK ? out_dev : in_dev;
    }
    pa_simple *s = pa_simple_new(nullptr, "chat", dir, dev.empty() ? nullptr : dev.c_str(), dir == PA_STREAM_PLAYBACK ? "call" : "call microphone",
                                 &spec, nullptr, &attr, &err);
    // say it once; the caller tries again now and then
    static std::atomic<bool> told{false};
    if (!s && !told.exchange(true)) emit(json11::Json::object{{"error", std::string("sound: ") + pa_strerror(err)}});
    return s;
}

class Speaker : public tgcalls::FakeAudioDeviceModule::Renderer {
public:
    ~Speaker() override {
        if (s_) pa_simple_free(s_);
    }
    bool Render(const tgcalls::AudioFrame &f) override {
        if (gen_ != dev_gen.load()) {
            gen_ = dev_gen.load();
            if (s_) pa_simple_free(s_);
            s_ = nullptr;
        }
        if (!s_ && !(s_ = open_pulse(PA_STREAM_PLAYBACK))) {
            std::this_thread::sleep_for(std::chrono::seconds(2));
            return false;
        }
        // mono: the module may hand two channels; take the left one
        const size_t n = f.num_samples;
        mono_.resize(n);
        for (size_t i = 0; i < n; i++) mono_[i] = f.audio_samples[i * f.num_channels];
        if (loud(mono_.data(), n, 1)) them_talk.loud_at = now_ms();
        if (deaf.load()) std::fill(mono_.begin(), mono_.end(), 0);
        pa_simple_write(s_, mono_.data(), n * 2, nullptr);
        return true;
    }
    // the write blocks as long as the sound card needs: no extra wait
    int32_t WaitForUs() override { return 0; }

private:
    pa_simple *s_ = nullptr;
    int gen_ = 0;
    std::vector<int16_t> mono_;
};

class Mic : public tgcalls::FakeAudioDeviceModule::Recorder {
public:
    ~Mic() override {
        if (s_) pa_simple_free(s_);
    }
    tgcalls::AudioFrame Record() override {
        tgcalls::AudioFrame f{};
        if (gen_ != dev_gen.load()) {
            gen_ = dev_gen.load();
            if (s_) pa_simple_free(s_);
            s_ = nullptr;
        }
        if (!s_ && !(s_ = open_pulse(PA_STREAM_RECORD))) {
            std::this_thread::sleep_for(std::chrono::seconds(2));
            return f;
        }
        if (pa_simple_read(s_, buf_.data(), buf_.size() * 2, nullptr) < 0) return f;
        if (!muted_.load()) {
            // it takes 20 ms at a time: one half waits for the other
            std::array<int16_t, 480> in = buf_;
            std::copy(in.begin(), in.end(), next_.begin() + (second_ ? 480 : 0));
            if (second_) {
                voice_clean(voice, next_.data());
                block_ = next_;
            }
            std::copy_n(block_.begin() + (second_ ? 0 : 480), 480, buf_.begin());
            second_ = !second_;
        }
        if (!muted_.load() && loud(buf_.data(), buf_.size(), 1)) me_talk.loud_at = now_ms();
        f.audio_samples = buf_.data();
        f.num_samples = buf_.size();
        f.bytes_per_sample = 2;
        f.num_channels = 1;
        f.samples_per_sec = 48000;
        return f;
    }
    int32_t WaitForUs() override { return 0; }

    std::atomic<bool> muted_{false};

private:
    pa_simple *s_ = nullptr;
    int gen_ = 0;
    std::array<int16_t, 480> buf_{};  // 10 ms
    std::array<int16_t, VOICE_BLOCK> block_{}, next_{};
    bool second_ = false;
};

// ---- video: frames into a file the window reads ----

// A frame file: 32 bytes of header ("UCV1", 4 spare, the frame's number
// (u64), width, height (u32)), then the frame as I420, at most MAX_W wide.
// The number moves on after the picture is in: a reader that sees it
// change reads the new one.
constexpr int MAX_W = 960, MAX_H = 960;
constexpr size_t HDR = 32, MAX_BYTES = size_t(MAX_W) * MAX_H * 3 / 2;

class FrameFile : public rtc::VideoSinkInterface<webrtc::VideoFrame> {
public:
    explicit FrameFile(const std::string &path) : path_(path) {
        int fd = open(path.c_str(), O_RDWR | O_CREAT | O_TRUNC | O_CLOEXEC, 0600);
        if (fd < 0) return;
        if (ftruncate(fd, HDR + MAX_BYTES) == 0) {
            void *p = mmap(nullptr, HDR + MAX_BYTES, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
            if (p != MAP_FAILED) mem_ = static_cast<uint8_t *>(p);
        }
        close(fd);
        if (mem_) memcpy(mem_, "UCV1", 4);
    }
    ~FrameFile() override {
        if (mem_) munmap(mem_, HDR + MAX_BYTES);
        unlink(path_.c_str());
    }
    const std::string &path() const { return path_; }
    void OnFrame(const webrtc::VideoFrame &f) override {
        if (!mem_) return;
        // 25 a second is plenty for a terminal
        auto now = std::chrono::steady_clock::now();
        if (now - last_ < std::chrono::milliseconds(38)) return;
        last_ = now;
        webrtc::scoped_refptr<webrtc::VideoFrameBuffer> b = f.video_frame_buffer();
        // phones send the camera's picture as it lies and say how to turn it
        if (f.rotation() != webrtc::kVideoRotation_0) {
            auto i420 = b->ToI420();
            if (i420) b = webrtc::I420Buffer::Rotate(*i420, f.rotation());
        }
        int w = b->width(), h = b->height();
        if (w <= 0 || h <= 0) return;
        if (w > MAX_W || h > MAX_H) {
            double k = std::min(double(MAX_W) / w, double(MAX_H) / h);
            int nw = std::max(2, int(w * k)) & ~1, nh = std::max(2, int(h * k)) & ~1;
            b = b->Scale(nw, nh);
            w = nw, h = nh;
        }
        auto i = b->ToI420();
        if (!i) return;
        w &= ~1, h &= ~1;
        uint8_t *y = mem_ + HDR, *u = y + size_t(w) * h, *v = u + size_t(w / 2) * (h / 2);
        for (int r = 0; r < h; r++) memcpy(y + size_t(r) * w, i->DataY() + size_t(r) * i->StrideY(), w);
        for (int r = 0; r < h / 2; r++) {
            memcpy(u + size_t(r) * (w / 2), i->DataU() + size_t(r) * i->StrideU(), w / 2);
            memcpy(v + size_t(r) * (w / 2), i->DataV() + size_t(r) * i->StrideV(), w / 2);
        }
        uint32_t dims[2] = {uint32_t(w), uint32_t(h)};
        memcpy(mem_ + 16, dims, 8);
        __atomic_store_n(reinterpret_cast<uint64_t *>(mem_ + 8), ++n_, __ATOMIC_RELEASE);
    }

private:
    std::string path_;
    uint8_t *mem_ = nullptr;
    uint64_t n_ = 0;
    std::chrono::steady_clock::time_point last_{};
};

const char *video_state_name(tgcalls::VideoState v) {
    switch (v) {
    case tgcalls::VideoState::Active: return "active";
    case tgcalls::VideoState::Paused: return "paused";
    default: return "inactive";
    }
}

const char *state_name(tgcalls::State s) {
    switch (s) {
    case tgcalls::State::WaitInit:
    case tgcalls::State::WaitInitAck: return "waiting";
    case tgcalls::State::Established: return "connected";
    case tgcalls::State::Reconnecting: return "reconnecting";
    case tgcalls::State::Failed: return "failed";
    }
    return "waiting";
}

}  // namespace

int main(int argc, char **argv) {
    (void)kRegistered;
    if (argc > 1 && std::string(argv[1]) == "--versions") {
        json11::Json::array v;
        for (auto &s : tgcalls::Meta::Versions()) v.push_back(s);
        emit(json11::Json::object{{"versions", v}, {"max_layer", tgcalls::Meta::MaxLayer()}});
        return 0;
    }

    std::string line, err;
    if (!std::getline(std::cin, line)) return 1;
    const auto cfg = json11::Json::parse(line, err);
    if (!err.empty()) {
        emit(json11::Json::object{{"error", "bad call settings: " + err}});
        return 1;
    }

    auto key = std::make_shared<std::array<uint8_t, tgcalls::EncryptionKey::kSize>>();
    const auto raw = unb64(cfg["key"].string_value());
    if (raw.size() != key->size()) {
        emit(json11::Json::object{{"error", "bad call key"}});
        return 1;
    }
    std::copy(raw.begin(), raw.end(), key->begin());

    tgcalls::Descriptor d{
        .version = cfg["version"].string_value(),
        .config = tgcalls::Config{
            .initializationTimeout = 30.,
            .receiveTimeout = 20.,
            .dataSaving = tgcalls::DataSaving::Never,
            .enableP2P = cfg["p2p"].bool_value(),
            .enableAEC = true,
            .enableNS = true,
            .enableAGC = true,
            .enableVolumeControl = true,
            .maxApiLayer = cfg["max_layer"].int_value(),
            .customParameters = cfg["custom"].string_value(),
        },
        .encryptionKey = tgcalls::EncryptionKey(key, cfg["outgoing"].bool_value()),
    };

    // Telegram's relays: as endpoints, and as TURN servers numbered in id order
    std::set<int64_t> ids;
    for (auto &s : cfg["servers"].array_items())
        if (s["type"].string_value() == "reflector") ids.insert(std::stoll(s["id"].string_value()));
    for (auto &s : cfg["servers"].array_items()) {
        const auto ip = s["ip"].string_value(), ip6 = s["ipv6"].string_value();
        const auto port = uint16_t(s["port"].int_value());
        if (s["type"].string_value() == "reflector") {
            const int64_t id = std::stoll(s["id"].string_value());
            const auto tag = unb64(s["peer_tag"].string_value());
            const bool tcp = s["tcp"].bool_value();
            if (tag.size() == 16 && !tcp) {
                tgcalls::Endpoint e{.endpointId = id, .host = {ip, ip6}, .port = port, .type = tgcalls::EndpointType::UdpRelay};
                memcpy(e.peerTag, tag.data(), 16);
                d.endpoints.push_back(e);
            }
            const uint8_t n = uint8_t(std::distance(ids.begin(), ids.find(id)) + 1);
            for (const auto &h : {ip, ip6})
                if (!h.empty())
                    d.rtcServers.push_back(tgcalls::RtcServer{
                        .id = n, .host = h, .port = port, .login = "reflector", .password = hex(tag), .isTurn = true, .isTcp = tcp});
        } else {
            for (const auto &h : {ip, ip6}) {
                if (h.empty()) continue;
                if (s["stun"].bool_value()) d.rtcServers.push_back(tgcalls::RtcServer{.host = h, .port = port, .isTurn = false});
                if (s["turn"].bool_value() && !s["username"].string_value().empty())
                    d.rtcServers.push_back(tgcalls::RtcServer{.host = h, .port = port, .login = s["username"].string_value(),
                                                              .password = s["password"].string_value(), .isTurn = true});
            }
        }
    }

    d.stateUpdated = [](tgcalls::State s) { emit(json11::Json::object{{"state", state_name(s)}}); };
    d.signalBarsUpdated = [](int n) { emit(json11::Json::object{{"bars", n}}); };
    d.remoteMediaStateUpdated = [](tgcalls::AudioState a, tgcalls::VideoState v) {
        emit(json11::Json::object{{"their_mic_off", a == tgcalls::AudioState::Muted}, {"their_video", video_state_name(v)}});
    };
    d.signalingDataEmitted = [](const std::vector<uint8_t> &data) {
        emit(json11::Json::object{{"signal", b64(data.data(), data.size())}});
    };
    voice = voice_new(cfg["voice_sample"].string_value().c_str(), [](const char *what) { emit(json11::Json::object{{"voice", what}}); });
    voice_mode(voice, voice_mode_named(cfg["voice"].is_string() ? cfg["voice"].string_value().c_str() : nullptr));
    tgcalls::FakeAudioDeviceModule::Options opts;
    opts.samples_per_sec = 48000;
    opts.num_channels = 1;
    {
        std::lock_guard<std::mutex> l(dev_mu);
        in_dev = cfg["input"].string_value();
        out_dev = cfg["output"].string_value();
    }
    auto mic = std::make_shared<Mic>();
    d.createAudioDeviceModule = tgcalls::FakeAudioDeviceModule::Creator(std::make_shared<Speaker>(), mic, opts);

    auto version = d.version;
    // video: theirs and our own picture into frame files for the window;
    // a camera from the start when this is a video call
    const std::string vdir = cfg["video_dir"].string_value().empty() ? "/tmp" : cfg["video_dir"].string_value();
    auto them = std::make_shared<FrameFile>(vdir + "/call-them-" + std::to_string(getpid()) + ".yuv");
    auto me = std::make_shared<FrameFile>(vdir + "/call-me-" + std::to_string(getpid()) + ".yuv");
    std::shared_ptr<tgcalls::VideoCaptureInterface> capture;
    std::string capturing = "off";
    auto start_capture = [&](const std::string &what) {
        // "test_screen": the test picture sent as a shared screen (tests)
        std::string device = what == "screen" ? "desktop_capturer_pipewire" : (what == "test" || what == "test_screen") ? "uc_test_pattern" : cfg["camera"].string_value();
        capture = tgcalls::VideoCaptureInterface::Create(tgcalls::StaticThreads::getThreads(), device, what == "screen" || what == "test_screen");
        if (capture) {
            capture->setOutput(me);
            capture->setState(tgcalls::VideoState::Active);
        }
        capturing = capture ? what : "off";
    };
    if (cfg["video"].bool_value()) start_capture("camera");
    d.videoCapture = capture;

    auto call = tgcalls::Meta::Create(version, std::move(d));
    if (!call) {
        emit(json11::Json::object{{"error", "this call version is not supported: " + version}});
        return 1;
    }
    call->setIncomingVideoOutput(them);
    emit(json11::Json::object{{"video_them", them->path()}, {"video_me", me->path()}, {"my_video", capturing}});

    // who is talking, checked a few times a second
    std::atomic<bool> talk_done{false};
    std::thread talk([&] {
        while (!talk_done.load()) {
            std::this_thread::sleep_for(std::chrono::milliseconds(150));
            auto now = now_ms();
            me_talk.check(now);
            them_talk.check(now);
        }
    });
    while (std::getline(std::cin, line)) {
        const auto m = json11::Json::parse(line, err);
        if (!err.empty()) continue;
        if (m["signal"].is_string()) {
            call->receiveSignalingData(unb64(m["signal"].string_value()));
        } else if (m["mute"].is_bool()) {
            mic->muted_ = m["mute"].bool_value();
            call->setMuteMicrophone(m["mute"].bool_value());
        } else if (m["deaf"].is_bool()) {
            deaf = m["deaf"].bool_value();
        } else if (m["voice"].is_string()) {
            voice_mode(voice, voice_mode_named(m["voice"].string_value().c_str()));
        } else if (m["voice_learn"].bool_value()) {
            voice_learn(voice);
        } else if (m["input"].is_string() || m["output"].is_string()) {
            {
                std::lock_guard<std::mutex> l(dev_mu);
                if (m["input"].is_string()) in_dev = m["input"].string_value();
                if (m["output"].is_string()) out_dev = m["output"].string_value();
            }
            dev_gen++;
        } else if (m["camera"].is_bool() || m["screen"].is_bool() || m["test_video"].is_bool() || m["test_screen"].is_bool()) {
            // our picture: the camera, the screen or the test pattern, or none
            std::string what = m["camera"].bool_value() ? "camera" : m["screen"].bool_value() ? "screen" : m["test_video"].bool_value() ? "test"
                             : m["test_screen"].bool_value() ? "test_screen" : "off";
            if (what == "off") {
                call->setVideoCapture(nullptr);
                capture.reset();
                capturing = "off";
            } else {
                start_capture(what);
                call->setVideoCapture(capture);
            }
            emit(json11::Json::object{{"my_video", capturing}});
        } else if (m["stop"].bool_value()) {
            break;
        }
    }
    talk_done = true;
    talk.join();

    // hang up: let it finish, briefly
    std::mutex mu;
    std::condition_variable cv;
    bool done = false;
    call->stop([&](tgcalls::FinalState) {
        std::lock_guard<std::mutex> l(mu);
        done = true;
        cv.notify_all();
    });
    {
        std::unique_lock<std::mutex> l(mu);
        cv.wait_for(l, std::chrono::seconds(3), [&] { return done; });
    }
    emit(json11::Json::object{{"state", "ended"}});
    fflush(stdout);
    _exit(0);
}

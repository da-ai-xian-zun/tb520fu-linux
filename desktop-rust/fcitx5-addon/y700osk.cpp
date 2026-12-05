// SPDX-License-Identifier: MIT
// Tiny fcitx5 C++ addon exposing `/y700osk` (`fyi.y700.OskCommit1`) on `org.fcitx.Fcitx5`
// so `tb520fu-osk` can commit CJK punctuation, emoji, symbols, and clipboard text directly
// into the focused input context (`ic->commitString(text)`) without touching the clipboard.

#include <cstddef>
#include <cstdint>
#include <string>

#include <fcitx-utils/dbus/bus.h>
#include <fcitx-utils/dbus/objectvtable.h>
#include <fcitx-utils/key.h>
#include <fcitx/addonfactory.h>
#include <fcitx/addoninstance.h>
#include <fcitx/addonmanager.h>
#include <fcitx/candidatelist.h>
#include <fcitx/event.h>
#include <fcitx/inputcontext.h>
#include <fcitx/inputcontextmanager.h>
#include <fcitx/inputpanel.h>
#include <fcitx/instance.h>
#include "dbus_public.h"

namespace fcitx {
namespace {

// Total per-call upper bound (64 KiB) and per-chunk Wayland text-input wire safety bound
// (3 KiB < libwayland's 4096-byte message ring limit).
constexpr std::size_t kMaxTotalCommitBytes = 65536;
constexpr std::size_t kMaxWaylandChunkBytes = 3072;
constexpr std::size_t kMaxKeyNameBytes = 128;
constexpr std::uint32_t kMaxXkbKeycode = 0xffffU;

bool isValidUtf8(const std::string &s) {
    const auto *bytes = reinterpret_cast<const unsigned char *>(s.data());
    std::size_t i = 0;
    const std::size_t n = s.size();
    while (i < n) {
        const unsigned char b0 = bytes[i];
        if (b0 == 0) {
            return false;
        }
        if (b0 < 0x80) {
            ++i;
        } else if (b0 >= 0xC2 && b0 <= 0xDF) {
            if (i + 1 >= n || (bytes[i + 1] & 0xC0) != 0x80) {
                return false;
            }
            i += 2;
        } else if (b0 >= 0xE0 && b0 <= 0xEF) {
            if (i + 2 >= n || (bytes[i + 1] & 0xC0) != 0x80 || (bytes[i + 2] & 0xC0) != 0x80) {
                return false;
            }
            if ((b0 == 0xE0 && bytes[i + 1] < 0xA0) || (b0 == 0xED && bytes[i + 1] >= 0xA0)) {
                return false;
            }
            i += 3;
        } else if (b0 >= 0xF0 && b0 <= 0xF4) {
            if (i + 3 >= n || (bytes[i + 1] & 0xC0) != 0x80 ||
                (bytes[i + 2] & 0xC0) != 0x80 || (bytes[i + 3] & 0xC0) != 0x80) {
                return false;
            }
            if ((b0 == 0xF0 && bytes[i + 1] < 0x90) || (b0 == 0xF4 && bytes[i + 1] >= 0x90)) {
                return false;
            }
            i += 4;
        } else {
            return false;
        }
    }
    return true;
}

std::size_t nextUtf8ChunkEnd(const std::string &s, std::size_t start, std::size_t maxBytes) {
    const std::size_t remaining = s.size() - start;
    if (remaining <= maxBytes) {
        return s.size();
    }
    std::size_t end = start + maxBytes;
    while (end > start && (static_cast<unsigned char>(s[end]) & 0xC0) == 0x80) {
        --end;
    }
    return (end > start) ? end : (start + maxBytes);
}

} // namespace

class OskCommitService : public dbus::ObjectVTable<OskCommitService> {
public:
    explicit OskCommitService(Instance *instance) : instance_(instance) {}

    bool commitString(const std::string &text) {
        if (text.empty()) {
            return false;
        }
        if (text.size() > kMaxTotalCommitBytes || !isValidUtf8(text)) {
            throw dbus::MethodCallError(
                "org.freedesktop.DBus.Error.InvalidArgs",
                "commit text exceeds 64 KiB or contains invalid UTF-8 / NUL");
        }
        auto *ic = focused();
        if (!ic) {
            return false;
        }
        std::size_t pos = 0;
        while (pos < text.size()) {
            const std::size_t end = nextUtf8ChunkEnd(text, pos, kMaxWaylandChunkBytes);
            ic->commitString(text.substr(pos, end - pos));
            pos = end;
        }
        return true;
    }

    bool forwardKey(const std::string &name, uint32_t xkbCode, bool isRelease) {
        if (name.empty() || name.size() > kMaxKeyNameBytes || !isValidUtf8(name) ||
            xkbCode > kMaxXkbKeycode) {
            throw dbus::MethodCallError(
                "org.freedesktop.DBus.Error.InvalidArgs",
                "key name or xkbCode out of bounds");
        }
        auto *ic = focused();
        if (!ic) {
            return false;
        }
        Key parsed(name);
        Key key(parsed.sym(), parsed.states(), static_cast<int>(xkbCode));
        if (!key.isValid()) {
            throw dbus::MethodCallError("org.freedesktop.DBus.Error.InvalidArgs", "bad key");
        }
        ic->forwardKey(key, isRelease);
        return true;
    }

    bool hasFocus() { return focused() != nullptr; }

private:
    InputContext *focused() {
        if (!instance_) {
            return nullptr;
        }
        auto *ic = instance_->inputContextManager().lastFocusedInputContext();
        return (ic && ic->hasFocus()) ? ic : nullptr;
    }

    FCITX_OBJECT_VTABLE_METHOD(commitString, "CommitString", "s", "b");
    FCITX_OBJECT_VTABLE_METHOD(forwardKey, "ForwardKey", "sub", "b");
    FCITX_OBJECT_VTABLE_METHOD(hasFocus, "HasFocus", "", "b");
    Instance *instance_;
};

class Y700OskAddon : public AddonInstance {
public:
    explicit Y700OskAddon(Instance *instance);

private:
    Instance *instance_;
    FCITX_ADDON_DEPENDENCY_LOADER(dbus, instance_->addonManager());
    OskCommitService service_;
};

Y700OskAddon::Y700OskAddon(Instance *instance) : instance_(instance), service_(instance) {
    if (auto *dbusAddon = dbus()) {
        if (auto *bus = dbusAddon->call<IDBusModule::bus>()) {
            bus->addObjectVTable("/y700osk", "fyi.y700.OskCommit1", service_);
        }
    }
}

class Y700OskFactory : public AddonFactory {
    AddonInstance *create(AddonManager *manager) override {
        return new Y700OskAddon(manager->instance());
    }
};

} // namespace fcitx

FCITX_ADDON_FACTORY_V2(y700osk, fcitx::Y700OskFactory);

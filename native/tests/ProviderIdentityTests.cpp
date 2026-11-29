// SPDX-License-Identifier: GPL-3.0-or-later
#include <windows.h>
#include <dinput.h>
#include <dinputd.h>

#include <cstdlib>
#include <iostream>
#include <string>

#include "../LogiControl.SemanticIpc/SemanticClient.h"

// Link the real COM provider against this in-memory IPC implementation. This
// test cannot connect to a running broker, enumerate HID, or generate force.
namespace {
unsigned connects{};
unsigned sends{};
unsigned closes{};
std::wstring boundPath;
logicontrol::ipc::MessageType lastMessage{};

void Require(bool condition, const char* message) {
    if (condition) return;
    std::cerr << message << '\n';
    std::exit(1);
}
}

namespace logicontrol::ipc {
SemanticClient::SemanticClient() = default;
SemanticClient::~SemanticClient() = default;

Result SemanticClient::ConnectAndBind(const wchar_t* devicePath) noexcept {
    ++connects;
    boundPath = devicePath;
    sessionId_ = 1;
    return Result::Ok;
}

bool SemanticClient::IsConnected() const noexcept { return sessionId_ != 0; }

void SemanticClient::Close() noexcept {
    if (sessionId_ != 0) ++closes;
    sessionId_ = 0;
}

Response SemanticClient::Send(MessageType type, std::span<const std::byte>) noexcept {
    Require(IsConnected(), "A callback sent IPC before binding.");
    ++sends;
    lastMessage = type;
    Response response{Result::Ok, {}};
    if (type == MessageType::UpsertEffect || type == MessageType::QueryEffect) {
        response.payload.resize(4);
        detail::Write32(response.payload, 0, 1);
    } else if (type == MessageType::QueryDeviceState) {
        response.payload.resize(24);
    }
    return response;
}
}

STDAPI DllGetClassObject(REFCLSID clsid, REFIID iid, void** object);
STDAPI DllCanUnloadNow();

namespace {
constexpr GUID kProviderClsid{
    0x32fc17a4, 0x0050, 0x419a, {0xbb, 0x41, 0x59, 0xb2, 0x28, 0xb5, 0xcf, 0xf4}};

void CheckCallbacks(IDirectInputEffectDriver& driver, DWORD id, bool accepted) {
    using logicontrol::ipc::MessageType;
    const auto previousSends = sends;
    const auto previousConnects = connects;
    auto check = [accepted, id](HRESULT result, MessageType expected) {
        if (accepted ? result != S_OK : result != E_INVALIDARG) {
            std::cerr << "Joystick ID " << id << ", message " << static_cast<unsigned>(expected)
                      << ", expected accepted=" << accepted << ", HRESULT=0x"
                      << std::hex << result << std::dec << '\n';
        }
        Require(accepted ? result == S_OK : result == E_INVALIDARG,
            "Provider callback accepted the wrong identity or rejected an initialized identity.");
        if (accepted) Require(lastMessage == expected, "Callback did not reach semantic IPC.");
    };
    check(driver.SetGain(id, 1000), MessageType::SetGain);
    check(driver.SendForceFeedbackCommand(id, DISFFC_RESET), MessageType::DeviceCommand);
    DIDEVICESTATE state{};
    state.dwSize = sizeof(state);
    check(driver.GetForceFeedbackState(id, &state), MessageType::QueryDeviceState);

    DWORD axis = DIDFT_ABSAXIS | DIDFT_MAKEINSTANCE(0);
    LONG direction = 0;
    DICONSTANTFORCE force{500};
    DIEFFECT effect{};
    effect.dwSize = sizeof(effect);
    effect.dwFlags = DIEFF_OBJECTIDS | DIEFF_CARTESIAN;
    effect.dwDuration = 250000;
    effect.dwGain = 10000;
    effect.dwTriggerButton = DIEB_NOTRIGGER;
    effect.cAxes = 1;
    effect.rgdwAxes = &axis;
    effect.rglDirection = &direction;
    effect.cbTypeSpecificParams = sizeof(force);
    effect.lpvTypeSpecificParams = &force;
    DWORD handle = 0;
    check(driver.DownloadEffect(id, 0, &handle, &effect, DIEP_ALLPARAMS), MessageType::UpsertEffect);
    if (accepted) Require(handle == 1, "Download did not return the broker effect handle.");
    check(driver.StartEffect(id, 1, 0, 1), MessageType::StartEffect);
    DWORD status{};
    check(driver.GetEffectStatus(id, 1, &status), MessageType::QueryEffect);
    check(driver.StopEffect(id, 1), MessageType::StopEffect);
    check(driver.DestroyEffect(id, 1), MessageType::DestroyEffect);
    Require(sends == previousSends + (accepted ? 8U : 0U), "Unexpected callback IPC count.");
    if (!accepted) Require(connects == previousConnects, "An invalid identity opened IPC.");
}
}

int main() {
    IClassFactory* factory = nullptr;
    Require(SUCCEEDED(DllGetClassObject(kProviderClsid, IID_IClassFactory,
        reinterpret_cast<void**>(&factory))), "Could not get the real provider class factory.");
    IDirectInputEffectDriver* driver = nullptr;
    Require(SUCCEEDED(factory->CreateInstance(nullptr, IID_IDirectInputEffectDriver,
        reinterpret_cast<void**>(&driver))), "Could not create the real provider.");
    factory->Release();

    // No DWORD value may double as the uninitialized marker, including zero
    // (the first Windows joystick) and the upper boundary of the ABI type.
    for (const DWORD id : {0UL, 1UL, static_cast<DWORD>(MAXDWORD)}) {
        CheckCallbacks(*driver, id, false);
        DIHIDFFINITINFO init{};
        init.dwSize = sizeof(init);
        wchar_t path[] = L"fake-provider-identity";
        init.pwszDeviceInterface = path;
        const auto previousConnects = connects;
        Require(driver->DeviceID(0x0800, id, TRUE, 0, nullptr) == E_INVALIDARG,
            "Missing initialization info was accepted.");
        CheckCallbacks(*driver, id, false);
        Require(driver->DeviceID(0x0800, id, TRUE, 0, &init) == S_OK, "DeviceID failed.");
        Require(connects == previousConnects, "DeviceID must keep IPC lazy.");
        CheckCallbacks(*driver, id ^ 1UL, false);
        CheckCallbacks(*driver, id, true);
        Require(boundPath == init.pwszDeviceInterface, "The provider bound the wrong path.");
        const auto previousCloses = closes;
        Require(driver->DeviceID(0x0800, id, FALSE, 0, nullptr) == S_OK, "Device close failed.");
        Require(closes == previousCloses + 1, "Closing the device did not close its IPC session.");
        CheckCallbacks(*driver, id, false);
        CheckCallbacks(*driver, 0, false);
    }
    driver->Release();
    Require(DllCanUnloadNow() == S_OK, "The provider leaked a COM object.");
    std::cout << "Provider identity lifecycle passed for IDs 0, 1, and MAXDWORD; fake IPC only.\n";
}

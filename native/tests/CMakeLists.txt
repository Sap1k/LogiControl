# SPDX-License-Identifier: GPL-3.0-or-later

function(logicontrol_native_test target source)
    add_executable(${target} ${source} ${ARGN})
    target_compile_features(${target} PRIVATE cxx_std_20)
    target_compile_definitions(${target} PRIVATE
        UNICODE _UNICODE DIRECTINPUT_VERSION=0x0800 WIN32_LEAN_AND_MEAN NOMINMAX)
    target_compile_options(${target} PRIVATE /W4 /WX /permissive- /guard:cf)
    target_link_options(${target} PRIVATE /guard:cf /DYNAMICBASE /NXCOMPAT)
    set_target_properties(${target} PROPERTIES
        MSVC_RUNTIME_LIBRARY "MultiThreaded$<$<CONFIG:Debug>:Debug>")
endfunction()

logicontrol_native_test(LogiControl.SemanticProtocolTests SemanticProtocolTests.cpp)
logicontrol_native_test(LogiControl.EffectMarshallerTests
    EffectMarshallerTests.cpp
    ../LogiControl.Ffb/src/EffectMarshaller.cpp)
logicontrol_native_test(LogiControl.SemanticClientSmoke
    SemanticClientSmoke.cpp
    ../LogiControl.SemanticIpc/SemanticClient.cpp)
target_link_libraries(LogiControl.SemanticClientSmoke PRIVATE advapi32)
logicontrol_native_test(LogiControl.ComAbiSmoke ComAbiSmoke.cpp)
logicontrol_native_test(LogiControl.ProviderIdentityTests
    ProviderIdentityTests.cpp
    ../LogiControl.Ffb/src/LogiControlFfb.cpp
    ../LogiControl.Ffb/src/EffectMarshaller.cpp)
target_link_libraries(LogiControl.ProviderIdentityTests PRIVATE advapi32 dxguid)
logicontrol_native_test(LogiControl.DirectInputHarness DirectInputHarness.cpp)

target_link_libraries(LogiControl.ComAbiSmoke PRIVATE dxguid)
target_link_libraries(LogiControl.DirectInputHarness PRIVATE dinput8 dxguid user32)

add_test(NAME semantic-protocol-vectors COMMAND LogiControl.SemanticProtocolTests)
add_test(NAME effect-marshaller COMMAND LogiControl.EffectMarshallerTests)
add_test(NAME provider-device-identity COMMAND LogiControl.ProviderIdentityTests)
add_test(
    NAME provider-com-abi
    COMMAND LogiControl.ComAbiSmoke $<TARGET_FILE:LogiControl.Ffb>)
foreach(product_id IN ITEMS c29a c29b c299 c298)
    add_test(
        NAME provider-lazy-device-open-${product_id}
        COMMAND LogiControl.ComAbiSmoke
            $<TARGET_FILE:LogiControl.Ffb>
            [[\\?\hid#vid_046d&pid_${product_id}#lazy-open-test]]
            --open-only)
endforeach()

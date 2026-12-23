# uc-tgcall: Telegram's call engine (tgcalls over the system tg_owt) for
# uc-telegram, as its own process. Audio goes through PulseAudio/PipeWire.
cmake_minimum_required(VERSION 3.20)
project(uc_tgcall CXX C)
set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
if(NOT CMAKE_BUILD_TYPE)
  set(CMAKE_BUILD_TYPE Release)
endif()

set(TGCALLS_DIR "$ENV{HOME}/.cache/underchat-build/src/tgcalls" CACHE PATH "tgcalls checkout")
set(T ${TGCALLS_DIR}/tgcalls)

find_package(tg_owt REQUIRED)
find_package(PkgConfig REQUIRED)
pkg_check_modules(DEPS REQUIRED IMPORTED_TARGET
  libavcodec libavformat libavutil libswresample libswscale openssl zlib libpulse-simple)

add_library(tgcalls STATIC
  ${T}/Instance.cpp
  ${T}/AudioDeviceHelper.cpp
  ${T}/ChannelManager.cpp
  ${T}/CodecSelectHelper.cpp
  ${T}/CryptoHelper.cpp
  ${T}/EncryptedConnection.cpp
  ${T}/FakeAudioDeviceModule.cpp
  ${T}/FakeVideoTrackSource.cpp
  ${T}/FieldTrialsConfig.cpp
  ${T}/InstanceImpl.cpp
  ${T}/LogSinkImpl.cpp
  ${T}/Manager.cpp
  ${T}/MediaManager.cpp
  ${T}/Message.cpp
  ${T}/NetworkManager.cpp
  ${T}/SctpDataChannelProviderInterfaceImpl.cpp
  ${T}/StaticThreads.cpp
  ${T}/TurnCustomizerImpl.cpp
  ${T}/VideoCaptureInterface.cpp
  ${T}/VideoCaptureInterfaceImpl.cpp
  ${T}/utils/gzip.cpp
  ${T}/v2/ContentNegotiation.cpp
  ${T}/v2/DirectNetworkingImpl.cpp
  ${T}/v2/ExternalSignalingConnection.cpp
  ${T}/v2/InstanceV2ReferenceImpl.cpp
  ${T}/v2/InstanceV2Impl.cpp
  ${T}/v2/NativeNetworkingImpl.cpp
  ${T}/v2/RawTcpSocket.cpp
  ${T}/v2/ReflectorPort.cpp
  ${T}/v2/ReflectorRelayPortFactory.cpp
  ${T}/v2/Signaling.cpp
  ${T}/v2/SignalingConnection.cpp
  ${T}/v2/SignalingEncryption.cpp
  ${T}/v2/SignalingSctpConnection.cpp
  ${T}/platform/tdesktop/DesktopInterface.cpp
  ${T}/platform/tdesktop/VideoCapturerInterfaceImpl.cpp
  ${T}/platform/tdesktop/VideoCapturerTrackSource.cpp
  ${T}/platform/tdesktop/VideoCameraCapturer.cpp
  ${T}/desktop_capturer/DesktopCaptureSource.cpp
  ${T}/desktop_capturer/DesktopCaptureSourceHelper.cpp
  ${T}/desktop_capturer/DesktopCaptureSourceManager.cpp
  ${T}/third-party/json11.cpp
)
target_include_directories(tgcalls PUBLIC ${TGCALLS_DIR} ${T})
target_compile_definitions(tgcalls PUBLIC TGCALLS_USE_STD_OPTIONAL PRIVATE WEBRTC_APP_TDESKTOP RTC_ENABLE_H265 RTC_ENABLE_VP9)
target_compile_options(tgcalls PRIVATE -w)
target_link_libraries(tgcalls PUBLIC tg_owt::tg_owt PkgConfig::DEPS rnnoise)

execute_process(COMMAND ${CMAKE_CURRENT_SOURCE_DIR}/../../common/get-voxlock.sh OUTPUT_VARIABLE VOXLOCK
  OUTPUT_STRIP_TRAILING_WHITESPACE COMMAND_ERROR_IS_FATAL ANY)
add_executable(uc-tgcall uc-tgcall.cpp ../../common/voice.c)
target_link_libraries(uc-tgcall PRIVATE tgcalls pthread ${CMAKE_DL_LIBS} m)
target_include_directories(uc-tgcall SYSTEM PRIVATE ${VOXLOCK}/include)

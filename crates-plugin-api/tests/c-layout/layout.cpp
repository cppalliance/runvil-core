// Compiles runvil_plugin.h as C++. The address taken below names
// `runvil_plugin` as C++ sees it: without the header's `extern "C"` block
// it would be a mangled name that `layout.c` never defines, and the link
// would fail.

#include <cstddef>

#include "runvil_plugin.h"

typedef RvStatus (*RvEntry)(RvCall *call);

extern "C" std::size_t rv_cpp_size_of_call(void) {
    return sizeof(RvCall);
}

extern "C" std::size_t rv_cpp_offset_of_call_resources(void) {
    return offsetof(RvCall, resources);
}

extern "C" std::size_t rv_cpp_size_of_attach_args(void) {
    return sizeof(RvAttachArgs);
}

extern "C" std::size_t rv_cpp_size_of_run_begin_args(void) {
    return sizeof(RvRunBeginArgs);
}

extern "C" std::size_t rv_cpp_size_of_pack_render_args(void) {
    return sizeof(RvPackRenderArgs);
}

extern "C" std::size_t rv_cpp_offset_of_pack_render_add_tool(void) {
    return offsetof(RvPackRenderArgs, add_tool);
}

extern "C" std::size_t rv_cpp_size_of_observe_replay_args(void) {
    return sizeof(RvPackObserveReplayArgs);
}

extern "C" std::size_t rv_cpp_offset_of_observe_replay_result(void) {
    return offsetof(RvPackObserveReplayArgs, result);
}

extern "C" std::size_t rv_cpp_size_of_tool_call_args(void) {
    return sizeof(RvToolCallArgs);
}

extern "C" std::size_t rv_cpp_offset_of_tool_call_model(void) {
    return offsetof(RvToolCallArgs, model);
}

extern "C" std::size_t rv_cpp_size_of_lua(void) {
    return sizeof(RvLua);
}

extern "C" std::size_t rv_cpp_size_of_pack_open_args(void) {
    return sizeof(RvPackOpenArgs);
}

extern "C" std::size_t rv_cpp_size_of_pack_help_args(void) {
    return sizeof(RvPackHelpArgs);
}

extern "C" RvEntry rv_cpp_entry(void) {
    return &runvil_plugin;
}

extern "C" std::size_t rv_cpp_offset_of_tool_call_emit(void) {
    return offsetof(RvToolCallArgs, emit);
}

extern "C" std::size_t rv_cpp_offset_of_tool_call_request_permission(void) {
    return offsetof(RvToolCallArgs, request_permission);
}

extern "C" std::size_t rv_cpp_offset_of_tool_call_permission_answer(void) {
    return offsetof(RvToolCallArgs, permission_answer);
}

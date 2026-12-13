// LOCAL PATCH (stt-server): see wrapper_chat.h.

#include "wrapper_chat.h"

#include <cstdint>
#include <exception>
#include <memory>
#include <random>
#include <set>
#include <stdexcept>
#include <string>
#include <vector>

#include "llama.cpp/common/chat.h"
#include "llama.cpp/common/common.h"
#include "llama.cpp/common/json.h"
#include "llama.cpp/common/sampling.h"

struct llama_rs_chat_templates {
    common_chat_templates_ptr templates;
};

struct llama_rs_chat_turn {
    common_chat_params params;
    common_chat_parser_params parser;
    common_sampler_ptr sampler;
    std::set<llama_token> keep_special;
    std::string stops;
    // The message as parsed by the previous call and the ids given to its tool calls, so a
    // streamed tool call keeps one id and each call sends only what is new.
    common_chat_msg previous;
    std::vector<std::string> tool_call_ids;
};

static char * dup_error(const std::string & message) {
    return llama_rs_dup_string(message);
}

static std::string new_tool_call_id() {
    static const char alphabet[] = "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    static thread_local std::mt19937 generator{std::random_device{}()};
    std::uniform_int_distribution<size_t> pick(0, sizeof(alphabet) - 2);
    std::string id = "call_";
    for (int i = 0; i < 24; ++i) {
        id += alphabet[pick(generator)];
    }
    return id;
}

// The JSON Schema a request's response_format asks for, or "" for free text.
static std::string response_schema(const common_json & body) {
    if (!body.contains("response_format") || body.at("response_format").is_null()) {
        return "";
    }
    const auto & format = body.at("response_format");
    const std::string type = format.value("type", "text");
    if (type == "json_object") {
        return common_json::object().dump();
    }
    if (type == "json_schema") {
        return format.at("json_schema").at("schema").dump();
    }
    return "";
}

static common_chat_templates_inputs chat_inputs(const common_json & body) {
    common_chat_templates_inputs inputs;
    inputs.messages = common_chat_msgs_parse_oaicompat(body.at("messages"));
    if (body.contains("tools") && !body.at("tools").is_null()) {
        inputs.tools = common_chat_tools_parse_oaicompat(body.at("tools"));
    }
    inputs.tool_choice = common_chat_tool_choice_parse_oaicompat(body.value("tool_choice", "auto"));
    inputs.parallel_tool_calls = body.value("parallel_tool_calls", false);
    inputs.json_schema = response_schema(body);
    inputs.reasoning_format = COMMON_REASONING_FORMAT_AUTO;
    if (body.contains("chat_template_kwargs") && !body.at("chat_template_kwargs").is_null()) {
        for (const auto & [key, value] : body.at("chat_template_kwargs").items()) {
            inputs.chat_template_kwargs[key] = value.dump();
        }
        const auto & kwargs = body.at("chat_template_kwargs");
        if (kwargs.contains("enable_thinking") && kwargs.at("enable_thinking").is_boolean()) {
            inputs.enable_thinking = kwargs.at("enable_thinking").get<bool>();
        }
    }
    return inputs;
}

static std::vector<llama_token> tokenize_one_piece(const llama_vocab * vocab, const std::string & text) {
    return common_tokenize(vocab, text, false, true);
}

// The sampler llama-server builds for a chat completion: the request's sampling options plus the
// grammar, its triggers and the thinking tags that the chat template asked for.
static common_params_sampling chat_sampling(
        const common_json & body,
        const common_chat_params & chat,
        const common_chat_templates_inputs & inputs,
        const llama_vocab * vocab,
        std::set<llama_token> & keep_special) {
    common_params_sampling sampling;
    if (body.contains("temperature") && !body.at("temperature").is_null()) {
        sampling.temp = body.at("temperature").get<float>();
    }
    if (body.contains("top_p") && !body.at("top_p").is_null()) {
        sampling.top_p = body.at("top_p").get<float>();
    }
    if (body.contains("seed") && !body.at("seed").is_null()) {
        sampling.seed = body.at("seed").get<unsigned int>();
    }
    if (body.contains("presence_penalty") && !body.at("presence_penalty").is_null()) {
        sampling.penalty_present = body.at("presence_penalty").get<float>();
    }
    if (body.contains("frequency_penalty") && !body.at("frequency_penalty").is_null()) {
        sampling.penalty_freq = body.at("frequency_penalty").get<float>();
    }

    if (!chat.grammar.empty()) {
        const bool tools = !inputs.tools.empty() && inputs.tool_choice != COMMON_CHAT_TOOL_CHOICE_NONE;
        sampling.grammar = common_grammar(
            tools ? COMMON_GRAMMAR_TYPE_TOOL_CALLS : COMMON_GRAMMAR_TYPE_OUTPUT_FORMAT, chat.grammar);
        sampling.grammar_lazy = chat.grammar_lazy;
    }
    sampling.generation_prompt = chat.generation_prompt;

    for (const auto & text : chat.preserved_tokens) {
        const auto ids = tokenize_one_piece(vocab, text);
        if (ids.size() == 1) {
            keep_special.insert(ids[0]);
        }
    }
    sampling.preserved_tokens = keep_special;
    for (const auto & trigger : chat.grammar_triggers) {
        if (trigger.type == COMMON_GRAMMAR_TRIGGER_TYPE_WORD) {
            const auto ids = tokenize_one_piece(vocab, trigger.value);
            if (ids.size() == 1) {
                if (keep_special.find(ids[0]) == keep_special.end()) {
                    throw std::runtime_error("grammar trigger word is not a preserved token: " + trigger.value);
                }
                sampling.grammar_triggers.push_back({COMMON_GRAMMAR_TRIGGER_TYPE_TOKEN, trigger.value, ids[0]});
                continue;
            }
        }
        sampling.grammar_triggers.push_back(trigger);
    }

    // The thinking block is the one place a lazy tool grammar must stay off, so the sampler needs
    // to know where it starts and ends.
    if (chat.supports_thinking && !chat.thinking_start_tag.empty() && !chat.thinking_end_tags.empty()) {
        sampling.reasoning_budget_start = tokenize_one_piece(vocab, chat.thinking_start_tag);
        for (const auto & tag : chat.thinking_end_tags) {
            sampling.reasoning_budget_end.push_back(tokenize_one_piece(vocab, tag));
        }
        sampling.reasoning_budget_forced = sampling.reasoning_budget_end.front();
    }
    return sampling;
}

static common_json delta_of(const common_chat_msg_diff & diff) {
    common_json delta = common_json::object();
    if (!diff.reasoning_content_delta.empty()) {
        delta["reasoning_content"] = diff.reasoning_content_delta;
    }
    if (!diff.content_delta.empty()) {
        delta["content"] = diff.content_delta;
    }
    if (diff.tool_call_index != std::string::npos) {
        common_json call = common_json::object();
        call["index"] = static_cast<uint64_t>(diff.tool_call_index);
        if (!diff.tool_call_delta.id.empty()) {
            call["id"] = diff.tool_call_delta.id;
            call["type"] = "function";
        }
        common_json function = common_json::object();
        if (!diff.tool_call_delta.name.empty()) {
            function["name"] = diff.tool_call_delta.name;
        }
        function["arguments"] = diff.tool_call_delta.arguments;
        call["function"] = function;
        common_json calls = common_json::array();
        calls.push_back(call);
        delta["tool_calls"] = calls;
    }
    return delta;
}

extern "C" struct llama_rs_chat_templates * llama_rs_chat_templates_init(const struct llama_model * model) {
    try {
        auto templates = std::make_unique<llama_rs_chat_templates>();
        templates->templates = common_chat_templates_init(model, "");
        return templates->templates ? templates.release() : nullptr;
    } catch (...) {
        return nullptr;
    }
}

extern "C" void llama_rs_chat_templates_free(struct llama_rs_chat_templates * templates) {
    delete templates;
}

extern "C" struct llama_rs_chat_turn * llama_rs_chat_turn_init(
        const struct llama_rs_chat_templates * templates,
        const struct llama_model * model,
        const char * request_json,
        char ** error) {
    if (error) {
        *error = nullptr;
    }
    try {
        if (!templates || !model || !request_json) {
            throw std::invalid_argument("missing argument");
        }
        const auto body = common_json::parse(request_json);
        auto inputs = chat_inputs(body);
        const auto vocab = llama_model_get_vocab(model);

        auto turn = std::make_unique<llama_rs_chat_turn>();
        turn->params = common_chat_templates_apply(templates->templates.get(), inputs);
        // The grammar of a response_format or a required tool call allows thinking before the
        // answer. With thinking off, a template that has a switch closes the block in the prompt;
        // one that has none leaves the grammar open to it, so ask for a grammar without thinking.
        if (!inputs.enable_thinking && !turn->params.grammar.empty() && !turn->params.grammar_lazy) {
            bool closed = false;
            for (const auto & tag : turn->params.thinking_end_tags) {
                closed = closed || turn->params.generation_prompt.find(tag) != std::string::npos;
            }
            if (!closed) {
                inputs.reasoning_format = COMMON_REASONING_FORMAT_NONE;
                turn->params = common_chat_templates_apply(templates->templates.get(), inputs);
            }
        }

        turn->parser = common_chat_parser_params(turn->params);
        turn->parser.reasoning_format = inputs.reasoning_format;
        turn->parser.parse_tool_calls = !inputs.tools.empty() && inputs.tool_choice != COMMON_CHAT_TOOL_CHOICE_NONE;
        if (!turn->params.parser.empty()) {
            turn->parser.parser.load(turn->params.parser);
        }

        auto sampling = chat_sampling(body, turn->params, inputs, vocab, turn->keep_special);
        turn->sampler.reset(common_sampler_init(model, sampling));
        if (!turn->sampler) {
            throw std::runtime_error("failed to create the sampler");
        }

        auto stops = common_json::array();
        for (const auto & stop : turn->params.additional_stops) {
            stops.push_back(stop);
        }
        turn->stops = stops.dump();
        return turn.release();
    } catch (const std::exception & exception) {
        if (error) {
            *error = dup_error(exception.what());
        }
        return nullptr;
    } catch (...) {
        if (error) {
            *error = dup_error("unknown error");
        }
        return nullptr;
    }
}

extern "C" void llama_rs_chat_turn_free(struct llama_rs_chat_turn * turn) {
    delete turn;
}

extern "C" const char * llama_rs_chat_turn_prompt(const struct llama_rs_chat_turn * turn) {
    return turn->params.prompt.c_str();
}

extern "C" const char * llama_rs_chat_turn_stops(const struct llama_rs_chat_turn * turn) {
    return turn->stops.c_str();
}

extern "C" bool llama_rs_chat_turn_keeps_special(const struct llama_rs_chat_turn * turn, llama_token token) {
    return turn->keep_special.find(token) != turn->keep_special.end();
}

extern "C" void llama_rs_chat_turn_accept_prompt(
        struct llama_rs_chat_turn * turn,
        const llama_token * tokens,
        size_t count) {
    for (size_t i = 0; i < count; ++i) {
        common_sampler_accept(turn->sampler.get(), tokens[i], false);
    }
}

extern "C" int32_t llama_rs_decode(struct llama_context * ctx, llama_token * tokens, int32_t count, char ** error) {
    *error = nullptr;
    try {
        const int32_t status = llama_decode(ctx, llama_batch_get_one(tokens, count));
        // The GPU works on after llama_decode returns; its errors come out of the wait.
        llama_synchronize(ctx);
        return status;
    } catch (const std::exception & exception) {
        *error = dup_error(exception.what());
    } catch (...) {
        *error = dup_error("unknown error");
    }
    return LLAMA_RS_DECODE_EXCEPTION;
}

extern "C" llama_token llama_rs_chat_turn_sample(
        struct llama_rs_chat_turn * turn,
        struct llama_context * ctx,
        int32_t idx) {
    try {
        const llama_token token = common_sampler_sample(turn->sampler.get(), ctx, idx);
        common_sampler_accept(turn->sampler.get(), token, true);
        return token;
    } catch (...) {
        return -1;
    }
}

extern "C" llama_rs_status llama_rs_chat_turn_parse(
        struct llama_rs_chat_turn * turn,
        const char * text,
        bool is_partial,
        char ** out_json,
        char ** error) {
    if (!turn || !text || !out_json) {
        return LLAMA_RS_STATUS_INVALID_ARGUMENT;
    }
    *out_json = nullptr;
    if (error) {
        *error = nullptr;
    }
    try {
        auto message = common_chat_parse(text, is_partial, turn->parser);
        message.set_tool_call_ids(turn->tool_call_ids, new_tool_call_id);

        auto deltas = common_json::array();
        for (const auto & diff : common_chat_msg_diff::compute_diffs(turn->previous, message)) {
            deltas.push_back(delta_of(diff));
        }
        common_json result = common_json::object();
        result["message"] = message.to_json_oaicompat();
        result["deltas"] = deltas;
        turn->previous = std::move(message);

        *out_json = llama_rs_dup_string(result.dump_safe());
        return *out_json ? LLAMA_RS_STATUS_OK : LLAMA_RS_STATUS_ALLOCATION_FAILED;
    } catch (const std::exception & exception) {
        if (error) {
            *error = dup_error(exception.what());
        }
        return LLAMA_RS_STATUS_EXCEPTION;
    } catch (...) {
        return LLAMA_RS_STATUS_EXCEPTION;
    }
}

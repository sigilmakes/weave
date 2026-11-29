local base_url = "http://127.0.0.1:8080/v1"
local auth = "none"
local context_window = 32768
local max_tokens = 8192
local limits = nil

if type(config) == "table" then
    if type(config.base_url) == "string" and config.base_url ~= "" then
        base_url = config.base_url
        if base_url:sub(-1) == "/" then
            base_url = base_url:sub(1, -2)
        end
    end
    if type(config.api_key) == "string" and config.api_key ~= "" then
        auth = config.api_key
    end
    if type(config.contextWindow) == "number" then
        context_window = config.contextWindow
    end
    if type(config.maxTokens) == "number" then
        max_tokens = config.maxTokens
    end
    if type(config.limits) == "table" then
        limits = {}
        if type(config.limits.contextWindow) == "number" then
            limits.contextWindow = config.limits.contextWindow
        end
        if type(config.limits.maxTokens) == "number" then
            limits.maxTokens = config.limits.maxTokens
        end
        if not next(limits) then
            limits = nil
        end
    end
end

local defaults = {
    contextWindow = context_window,
    maxTokens = max_tokens,
    input = {"text"},
    reasoning = false,
    cost = {input = 0, output = 0, cacheRead = 0, cacheWrite = 0},
}

local providers = {{
    name = "llama-swap",
    protocol = "openai",
    url = base_url,
    auth = auth,
    defaults = defaults,
}}

if limits then
    providers[1].limits = limits
end

return {providers = providers}

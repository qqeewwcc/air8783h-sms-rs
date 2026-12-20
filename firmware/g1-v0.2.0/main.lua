-- Air8783H G1 minimal authenticated local-USB bridge prototype.
-- Keeps SMSPC receive path. Sending uses only LuatOS sms.send; no MQTT/SIP.
PROJECT = "air8783h_g1_bridge"
VERSION = "g1-bridge-0.2.0"
local TAG = "SMSPC"
local ALLOW_SEND = true
local MAX_LINE = 4096
local uartid = uart.VUART_0

local function esc(s)
    s = tostring(s or "")
    s = s:gsub("\\", "\\\\"):gsub('"', '\\"'):gsub("\r", ""):gsub("\n", "\\n")
    return s
end
local function emit(s) log.info(TAG, s) end
local function hash(s) return tostring(crypto.sha256(s)):lower() end
local function kvget(k)
    local ok, v = pcall(function() fskv.init(); return fskv.get(k) end)
    if ok then return v end
    return nil
end
local function kvset(k, v) pcall(function() fskv.init(); fskv.set(k, v) end) end

math.randomseed(os.time())
local BOOT_TAG = string.format("%03d", math.random(0, 999))
local sms_seq = 0
local function ss(s) return (tostring(s or ""):gsub("[\t\r\n]", " ")) end
local function q_load() local v = kvget("smsq"); return v and tostring(v) or "" end
local function q_add(id, num, txt)
    local lines = {}
    for l in q_load():gmatch("[^\n]+") do lines[#lines + 1] = l end
    lines[#lines + 1] = table.concat({ id, ss(num), ss(txt), tostring(os.time()) }, "\t")
    while #lines > 100 do table.remove(lines, 1) end
    kvset("smsq", table.concat(lines, "\n"))
end

-- Preserve the G0 receive contract and fskv queue.
sms.setNewSmsCb(function(num, txt, metas)
    local mt = ""
    if type(metas) == "table" then mt = tostring(metas.time or "") end
    sms_seq = sms_seq + 1
    local id = string.format("%d-%d-%s", os.time(), sms_seq, BOOT_TAG)
    emit(string.format('{"type":"sms","id":"%s","from":"%s","text":"%s","meta_time":"%s"}',
        id, esc(num), esc(txt), esc(mt)))
    q_add(id, num, txt)
end)
emit(string.format('{"type":"ready","ver":"%s"}', VERSION))
for l in q_load():gmatch("[^\n]+") do
    local id, num, txt, ts = l:match("^([^\t]*)\t([^\t]*)\t([^\t]*)\t(%d+)$")
    if num then
        emit(string.format('{"type":"sms","cached":1,"id":"%s","from":"%s","text":"%s","meta_time":"%s"}',
            id, esc(num), esc(txt), ts))
    end
end

-- Keep G0 watchdog fed; no MQTT/SIP/AirCloud modules are loaded here.
do
    local ok, wdt = pcall(require, "exair153x_wdt")
    if ok and wdt then pcall(function() wdt.init({ wdt_pin = 23 }) end) end
end

local function new_token()
    local ok, uid = pcall(mcu.unique_id)
    if not ok or uid == nil then uid = "" end
    local ok2, ticks = pcall(mcu.ticks)
    if not ok2 then ticks = 0 end
    return hash("g1|" .. tostring(uid) .. "|" .. tostring(os.time()) .. "|" ..
        tostring(ticks) .. "|" .. tostring(math.random(1, 99999999)))
end
local token = kvget("g1tok")
if type(token) ~= "string" or #token ~= 64 or token:match("^[0-9a-f]+$") == nil then token = nil end
local last_seq = tonumber(kvget("g1seq")) or 0
local last_req = kvget("g1lastreq")
local last_resp = kvget("g1lastresp")
local evjob = kvget("g1evjob") or ""
local evseq = tonumber(kvget("g1evseq")) or 0
local sent_event = kvget("g1evsent")
if sent_event == "" then sent_event = nil end
local reports_raw = kvget("g1evreports") or ""
local report_event = nil
local report_count, sent_count = 0, sent_event and 1 or 0
local report_refs = {}
for r, s in reports_raw:gmatch("([^,\n]+),([^\n]+)") do
    report_count = report_count + 1
    report_refs[#report_refs + 1] = r
    report_event = json.encode({ msg_ref = tonumber(r) or 0, status = tonumber(s) or -1 })
end

local function canonical(fields)
    local out = {}
    for i = 1, #fields do
        local v = tostring(fields[i])
        out[#out + 1] = tostring(#v) .. ":" .. v
    end
    return table.concat(out, "|")
end
local function request_mac(t, o)
    return hash(t .. "\n" .. canonical({ "req", 1, o.req, o.seq, o.cmd, o.to or "", o.body or "" }))
end
local function response_mac(t, r)
    return hash(t .. "\n" .. canonical({ "resp", 1, r.req, r.seq, r.ok, r.code, r.state, r.parts or 0, r.detail or "" }))
end

if pcall(uart.setup, uartid, 115200, 8, 1, uart.NONE, uart.LSB, 4096) then
    emit(string.format('{"type":"g1bridge","probe":"boot","ver":"%s","uart_id":"%s","paired":%s}',
        VERSION, esc(uartid), tostring(token ~= nil)))
else
    emit('{"type":"g1bridge","probe":"boot","error":"uart_setup_failed"}')
end

local function send_line(s) uart.write(uartid, s .. "\n") end
local LAST_SIGNED = nil
local function signed_reply(req, seq, ok, code, state, parts, detail)
    local r = { v = 1, req = req, seq = seq, ok = ok, code = code, state = state,
        parts = parts or 0, detail = detail or "" }
    r.mac = response_mac(token, r)
    LAST_SIGNED = json.encode(r)
    send_line(LAST_SIGNED)
end

local function valid_req(s) return type(s) == "string" and #s >= 1 and #s <= 48 and s:match("^[%w_-]+$") ~= nil end
local function status_detail()
    return VERSION .. ";sent=" .. (sent_event or "none") .. ";report=" .. (report_event or "none")
        .. ";reports=" .. tostring(report_count) .. ";sents=" .. tostring(sent_count)
        .. ";refs=" .. table.concat(report_refs, ",")
        .. ";pairs=" .. (reports_raw ~= "" and reports_raw:gsub("\n", ",") or "none")
        .. ";event_seq=" .. tostring(evseq) .. ";job=" .. (evjob ~= "" and evjob or "none")
end
local function reset_events(req)
    sent_event, report_event, report_count, sent_count, report_refs = nil, nil, 0, 0, {}
    reports_raw, evjob, evseq = "", req, 0
    kvset("g1evjob", evjob)
    kvset("g1evseq", "0")
    kvset("g1evsent", "")
    kvset("g1evreports", "")
    kvset("g1evseq", "0")
end
local function handle_line(line)
    if line == "G1PAIR" then
        if token == nil then
            token = new_token()
            kvset("g1tok", token)
            last_seq, last_req, last_resp = 0, nil, nil
            kvset("g1seq", "0")
            kvset("g1lastreq", "")
            kvset("g1lastresp", "")
            emit('{"type":"g1bridge","probe":"paired"}')
            send_line(json.encode({ type = "g1pair", v = 1, token = token }))
        else
            send_line(json.encode({ type = "g1pair", v = 1, error = "already_paired" }))
        end
        return
    end
    if line == "G1REPAIR" then
        -- Explicit local re-provisioning for a new Windows user/machine whose
        -- DPAPI checkpoint cannot be migrated. Invalidates the old host token.
        token = new_token()
        kvset("g1tok", token)
        last_seq, last_req, last_resp = 0, nil, nil
        kvset("g1seq", "0")
        kvset("g1lastreq", "")
        kvset("g1lastresp", "")
        reset_events("")
        emit('{"type":"g1bridge","probe":"repaired"}')
        send_line(json.encode({ type = "g1pair", v = 1, token = token }))
        return
    end
    local okj, o = pcall(json.decode, line)
    if token == nil or not okj or type(o) ~= "table" then
        send_line('{"type":"g1bridge","ok":false,"code":"BAD_OR_UNPAIRED"}')
        return
    end
    local req, seq, cmd = o.req, tonumber(o.seq), o.cmd
    if not valid_req(req) or seq == nil or seq < 1 or seq > 9007199254740991
        or type(cmd) ~= "string" or o.mac ~= request_mac(token, o) then
        signed_reply(valid_req(req) and req or "invalid", seq or 0, false, "BAD_AUTH", "rejected", 0, "")
        return
    end
    -- Exact same request may be retried only to retrieve the cached result.
    if req == last_req and seq == last_seq and last_resp ~= nil then
        send_line(last_resp)
        return
    end
    if seq <= last_seq then
        signed_reply(req, seq, false, "REPLAY", "rejected", 0, "")
        return
    end
    last_seq, last_req = seq, req
    kvset("g1seq", tostring(seq))
    kvset("g1lastreq", req)
    if cmd == "ping" then
        signed_reply(req, seq, true, "OK", "pong", 0, VERSION)
    elseif cmd == "status" then
        signed_reply(req, seq, true, "OK", "ready", 0, status_detail())
    elseif cmd == "self_test" then
        local oknum, number = pcall(mobile.number)
        local to = oknum and type(number) == "string" and number:gsub("%s+", "") or ""
        local body = "Air8783H G1 self-test only."
        if not ALLOW_SEND then
            signed_reply(req, seq, false, "SEND_DISABLED", "failed", 0, "")
        elseif #to < 3 or #to > 20 or to:match("^%+?%d+$") == nil then
            signed_reply(req, seq, false, "NO_SELF_NUMBER", "failed", 0, "")
        else
            reset_events(req)
            local okcall, r = pcall(sms.send, to, body, true, true)
            local accepted = okcall and (r == true or (type(r) == "number" and r >= 0))
            if accepted then
                signed_reply(req, seq, true, "OK", "accepted", 1, "")
            else
                signed_reply(req, seq, false, "SEND_REJECTED", "failed", 0, "")
            end
        end
    elseif cmd == "send" then
        local to, body = tostring(o.to or ""), tostring(o.body or "")
        -- Explicit local diagnostic alias: resolve inside firmware, never log the number.
        if to == "self" then
            local oknum, number = pcall(mobile.number)
            to = oknum and type(number) == "string" and number:gsub("%s+", "") or ""
        end
        local okaddr = #to >= 3 and #to <= 20 and to:match("^%+?%d+$") ~= nil
        -- V2 experiment: pass the complete Unicode draft once to LuatOS,
        -- letting the modem select GSM-7/UCS2 and generate concatenated parts.
        local okbody = type(body) == "string" and #body >= 1 and #body <= 8192
            and utf8.len(body) ~= nil and not body:find("%z", 1, true)
        if not ALLOW_SEND then
            signed_reply(req, seq, false, "SEND_DISABLED", "failed", 0, "")
        elseif not okaddr then
            signed_reply(req, seq, false, "BAD_ADDRESS", "failed", 0, "")
        elseif not okbody then
            -- Only malformed UTF-8, empty or oversized drafts are rejected.
            signed_reply(req, seq, false, "UNSUPPORTED_BODY", "failed", 0, "")
        else
            reset_events(req)
            local okcall, r = pcall(sms.send, to, body, true, true)
            local accepted = okcall and (r == true or (type(r) == "number" and r >= 0))
            if accepted then
                signed_reply(req, seq, true, "OK", "accepted", 1, "")
            else
                signed_reply(req, seq, false, "SEND_REJECTED", "failed", 0, "")
            end
        end
    else
        signed_reply(req, seq, false, "UNSUPPORTED_CMD", "failed", 0, "")
    end
    -- Cache only the final response emitted for this request.
    -- Keep the last final response; an identical retried request does not resend SMS.
    last_resp = LAST_SIGNED
    kvset("g1lastresp", last_resp or "")
end

local rxbuf = ""
pcall(uart.on, uartid, "receive", function(id)
    pcall(function()
        local data = uart.read(id, 4096)
        if not data or #data == 0 then return end
        if #rxbuf + #data > MAX_LINE then rxbuf = "" end
        rxbuf = rxbuf .. data
        while true do
            local p = rxbuf:find("\n", 1, true)
            if not p then break end
            local line = rxbuf:sub(1, p - 1):gsub("\r$", "")
            rxbuf = rxbuf:sub(p + 1)
            if #line > 0 and #line <= MAX_LINE then pcall(handle_line, line) end
        end
    end)
end)
pcall(sys.subscribe, "VUART_STATE", function(id, state)
    emit(string.format('{"type":"g1bridge","probe":"state","id":"%s","state":"%s"}', esc(id), esc(state)))
end)
pcall(sys.subscribe, "SMS_SENT", function(result, rp_cause, _rp_cause_str, msg_ref, error_code)
    sent_count = sent_count + 1
    sent_event = json.encode({ result = result == true, rp_cause = tonumber(rp_cause) or 0,
        msg_ref = tonumber(msg_ref) or 0, error_code = tonumber(error_code) or 0 })
    evseq = evseq + 1
    kvset("g1evseq", tostring(evseq))
    kvset("g1evsent", sent_event)
    emit(string.format('{"type":"g1bridge","event":"SMS_SENT","result":%s,"msg_ref":%s,"error_code":%s}',
        tostring(result == true), tostring(tonumber(msg_ref) or 0), tostring(tonumber(error_code) or 0)))
end)
pcall(sys.subscribe, "SMS_REPORT", function(msg_ref, status)
    report_count = report_count + 1
    report_refs[#report_refs + 1] = tostring(tonumber(msg_ref) or 0)
    local r, s = tostring(tonumber(msg_ref) or 0), tostring(tonumber(status) or -1)
    reports_raw = reports_raw .. (reports_raw ~= "" and "\n" or "") .. r .. "," .. s
    evseq = evseq + 1
    kvset("g1evreports", reports_raw)
    kvset("g1evseq", tostring(evseq))
    report_event = json.encode({ msg_ref = tonumber(msg_ref) or 0, status = tonumber(status) or -1 })
    emit(string.format('{"type":"g1bridge","event":"SMS_REPORT","msg_ref":%s,"status":%s}',
        tostring(tonumber(msg_ref) or 0), tostring(tonumber(status) or -1)))
end)
sys.taskInit(function()
    local n = 0
    while true do
        -- Same liveness contract as G0: desktop needs type=alive to stay online.
        sys.wait(15000)
        n = n + 1
        emit(string.format('{"type":"alive","n":%d}', n))
    end
end)
sys.run()

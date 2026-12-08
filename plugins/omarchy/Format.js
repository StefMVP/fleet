.pragma library

var GIB = 1073741824
var MIB = 1048576

function toList(value) {
  if (!value) return []
  if (Array.isArray(value)) return value
  if (typeof value.length === "number") {
    var out = []
    for (var i = 0; i < value.length; i++) out.push(value[i])
    return out
  }
  return []
}

function clamp(value, lo, hi) {
  var n = Number(value)
  if (!isFinite(n)) return lo
  return Math.max(lo, Math.min(hi, n))
}

function sanitizeText(value, maxLen) {
  var text = String(value === undefined || value === null ? "" : value)
  text = text.replace(/[\x00-\x1f\x7f]+/g, " ").replace(/\s+/g, " ").trim()
  var limit = maxLen > 0 ? maxLen : 64
  if (text.length > limit) return text.slice(0, limit - 1).trim() + "…"
  return text
}

function formatPercent(value) {
  if (value === null || value === undefined) return "—"
  var n = Number(value)
  if (!isFinite(n)) return "—"
  return Math.round(clamp(n, 0, 100)) + "%"
}

function formatBytes(bytes) {
  var n = Number(bytes)
  if (!isFinite(n) || n < 0) return "—"
  var gib = n / GIB
  if (gib >= 1024) return (gib / 1024).toFixed(1) + " TiB"
  if (gib >= 100) return Math.round(gib) + " GiB"
  if (gib >= 1) return gib.toFixed(1) + " GiB"
  return Math.round(n / MIB) + " MiB"
}

function formatBytesShort(bytes) {
  var n = Number(bytes)
  if (!isFinite(n) || n < 0) return "—"
  var gib = n / GIB
  if (gib >= 1024) return (gib / 1024).toFixed(1) + "T"
  if (gib >= 100) return Math.round(gib) + "G"
  if (gib >= 1) return gib.toFixed(1) + "G"
  return Math.round(n / MIB) + "M"
}

function formatMbShort(mb) {
  var n = Number(mb)
  if (!isFinite(n) || n <= 0) return "—"
  if (n >= 1024) {
    var gib = n / 1024
    return (gib >= 10 ? Math.round(gib) : gib.toFixed(1)) + "G"
  }
  return Math.round(n) + "M"
}

function formatAge(seconds) {
  var s = Math.max(0, Math.floor(Number(seconds) || 0))
  if (s < 60) return s + "s"
  var m = Math.floor(s / 60)
  if (m < 60) return m + "m"
  var h = Math.floor(m / 60)
  if (h < 24) return h + "h"
  return Math.floor(h / 24) + "d"
}

function formatTemp(tempC) {
  if (tempC === null || tempC === undefined) return ""
  var n = Number(tempC)
  if (!isFinite(n)) return ""
  return Math.round(n) + "°C"
}

function barHostLabel(name) {
  var clean = sanitizeText(name, 14)
  var mini = clean.match(/^mini(\d+)$/i)
  if (mini) return "m" + mini[1]
  return clean
}

function barSlotText(host, loaded) {
  if (!loaded || !host) return "—"
  if (host.offloadSlots) return host.offloadSlots.used + "/" + host.offloadSlots.total
  return host.online ? "—" : "off"
}

function offloadDetails(host) {
  var slots = host.offloadSlots
  if (!slots) return "Offload slots · unavailable"
  var held = slots.claimPool ? " claimed" : " occupied"
  var commands = slots.commandSlots === null ? "command count unavailable" : slots.commandSlots + " commands running"
  return "Offload slots · " + barSlotText(host, true) + held + "\n" + commands + " · " + slots.free + " free"
}

function slotDetails(jobs) {
  if (!jobs || !jobs.available) return ""
  var slots = toList(jobs.slots)
  if (!slots.length) return "Size estimates unavailable"
  return slots.map(s => s.cpus + " vCPU / " + s.gib + " GiB: " + s.free + " free · " + sanitizeText(s.limit, 80)).join("\n")
}

function barRatio(host, loaded) {
  if (!loaded || !host || !host.online || !host.cpu) return 0
  return clamp(Number(host.cpu.percent) / 100, 0, 1)
}

function summarizeFleet(snapshot) {
  if (!snapshot || !snapshot.scheduler) return ""
  var s = snapshot.scheduler
  if (!s.ok) return sanitizeText(s.error || "Scheduler unavailable", 48)
  var parts = []
  var active = Math.max(0, Math.floor(Number(s.activeJobs) || 0))
  parts.push(active === 1 ? "1 job" : active + " jobs")
  if (Number(s.budgetCpus) > 0) {
    parts.push(Math.max(0, Math.floor(Number(s.usedCpus) || 0)) + "/" + Math.floor(Number(s.budgetCpus)) + " vCPU")
  }
  if (Number(s.queuedJobs) > 0) {
    parts.push(Math.floor(Number(s.queuedJobs)) + " queued")
  }
  if (s.draining) {
    parts.push("draining")
  }
  return parts.join(" · ")
}

function cpuSubline(host) {
  if (!host || !host.cpu) return ""
  var parts = []
  if (host.jobs && host.jobs.available && host.jobs.budgetCpus > 0 && host.jobs.usedCpus > 0) {
    parts.push(host.jobs.usedCpus + "/" + host.jobs.budgetCpus + "c")
  } else {
    parts.push(host.cpu.cores + "c")
  }
  if (Number(host.cpu.wait) >= 0.5) {
    parts.push(Math.round(Number(host.cpu.wait)) + "% pressure")
  }
  return parts.join(" · ")
}

function gpuMetaLine(gpu) {
  if (!gpu || !gpu.available) return ""
  var parts = []
  if (gpu.memTotalMb > 0) {
    parts.push(formatMbShort(gpu.memUsedMb) + "/" + formatMbShort(gpu.memTotalMb))
  }
  var temp = formatTemp(gpu.tempC)
  if (temp) parts.push(temp)
  return parts.join(" · ")
}

function formatBudgetGb(usedMb, budgetMb) {
  var b = Number(budgetMb)
  if (!isFinite(b) || b <= 0) return ""
  var u = Math.max(0, Number(usedMb) || 0)
  var uGib = u / 1024
  var bGib = b / 1024
  var uText = u === 0 ? "0" : (uGib >= 10 || Math.abs(uGib - Math.round(uGib)) < 0.05 ? String(Math.round(uGib)) : uGib.toFixed(1))
  var bText = bGib >= 10 ? String(Math.round(bGib)) : bGib.toFixed(1)
  return uText + "/" + bText + "G"
}

function ramSubline(host) {
  if (!host || !host.ram) return ""
  var parts = [formatBytes(host.ram.availableBytes) + " free"]
  if (host.jobs && host.jobs.available && host.jobs.budgetMemoryMb > 0) {
    parts.push(formatBudgetGb(host.jobs.usedMemoryMb, host.jobs.budgetMemoryMb) + " jobs")
  }
  if (Number(host.ram.wait) >= 0.5) {
    parts.push(Number(host.ram.wait).toFixed(1) + "% wait")
  } else if (Number(host.ram.swapUsedBytes) >= GIB) {
    parts.push(formatBytesShort(host.ram.swapUsedBytes) + " swap")
  }
  return parts.join(" · ")
}

function storageSubline(host) {
  if (!host || !host.storage) return ""
  var parts = [formatBytes(host.storage.usedBytes) + " / " + formatBytes(host.storage.totalBytes)]
  if (Number(host.storage.ioWait) >= 2.0) {
    parts.push(Number(host.storage.ioWait).toFixed(1) + "% I/O wait")
  }
  return parts.join(" · ")
}

function barFlowText(flow, loaded) {
  if (!loaded || !flow || flow.score === undefined || flow.score === null) return "—"
  var n = Number(flow.score)
  if (!isFinite(n)) return "—"
  return String(Math.round(clamp(n, 0, 100)))
}

function barFlowRatio(flow, loaded) {
  if (!loaded || !flow || flow.score === undefined || flow.score === null) return 0
  return clamp(Number(flow.score) / 100, 0, 1)
}

function formatDurationShort(seconds) {
  var s = Number(seconds)
  if (!isFinite(s) || s < 0) return "—"
  if (s < 10) return s.toFixed(1) + "s"
  if (s < 60) return Math.round(s) + "s"
  var m = Math.floor(s / 60)
  var rem = Math.round(s % 60)
  if (m < 60) return rem > 0 ? m + "m" + (rem < 10 ? "0" : "") + rem + "s" : m + "m"
  var h = Math.floor(m / 60)
  var rm = m % 60
  return rm > 0 ? h + "h" + rm + "m" : h + "h"
}

function formatQueueShort(seconds) {
  if (seconds === null || seconds === undefined) return "—"
  var s = Number(seconds)
  if (!isFinite(s) || s < 0) return "—"
  if (s < 10) return s.toFixed(1) + "s"
  return formatDurationShort(s)
}

function flowPenaltyChips(flow) {
  if (!flow || !flow.penalties) return []
  var p = flow.penalties
  var specs = [
    ["queue", "queue"],
    ["waste", "waste"],
    ["setup", "setup"],
    ["routing", "routing"],
    ["offline", "offline"]
  ]
  var out = []
  for (var i = 0; i < specs.length; i++) {
    var val = Math.round(Number(p[specs[i][0]]) || 0)
    if (val >= 3) out.push("-" + val + " " + specs[i][1])
  }
  return out
}

function deployStatusText(land) {
  if (!land || !land.available) return "unavailable"
  var st = String(land.deployStatus || "")
  if (st === "shadow_built" || st === "succeeded") {
    return "built (" + formatDurationShort(land.deployBuildSec) + ")"
  }
  if (st === "build_failed" || st === "release_failed") {
    return "failed"
  }
  return st ? sanitizeText(st, 18) : "idle"
}

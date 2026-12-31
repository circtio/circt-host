// Common signal and edge interface for generated standalone RTL models.
// The including translation unit supplies Model, port_names, input_count,
// input_csv and output_csv. Board-specific devices belong to their host.
#include <algorithm>
#include <cstddef>
#include <new>

namespace {
constexpr unsigned port_count = sizeof(port_names) / sizeof(port_names[0]);

unsigned port_index(const char *name) {
  if (name)
    for (unsigned i = 0; i < port_count; ++i)
      if (std::strcmp(name, port_names[i]) == 0)
        return i;
  return port_count;
}
} // namespace

extern "C" {
void *sim_create(const void *, size_t, unsigned, char **) {
  return new (std::nothrow) Model{};
}

void sim_destroy(Model *model) { delete model; }
void sim_free_error(char *) {}

int sim_get_caps(Model *, uint32_t *flags) {
  if (!flags)
    return 0;
  *flags = 1; // SIM_CAP_SIGNAL_INDEX
  return 1;
}

int sim_signal(Model *model, unsigned op, const char *name, unsigned idx,
               uint64_t value, uint64_t *out) {
  if (!model || !out)
    return 0;
  if (op < 4 || op == 6)
    idx = port_index(name);
  *out = 0;
  if (op == 0) {
    *out = idx < port_count;
    return 1;
  }
  if (idx >= port_count)
    return 0;
  if (op == 6) {
    *out = port_widths[idx];
    return 1;
  }
  // Require explicit word access for ports wider than a scalar ABI call.
  if (op != 1 && port_widths[idx] > 64)
    return 0;
  switch (op) {
  case 1: *out = idx; return 1;
  case 2:
  case 4: *out = model->read(idx); return 1;
  case 3:
  case 5:
    if (idx >= input_count)
      return 0;
    model->write(idx, value);
    return 1;
  default: return 0;
  }
}

int sim_peek_word_by_idx(Model *model, unsigned idx, unsigned word, uint64_t *out) {
  if (!model || !out || idx >= port_count || word >= (port_widths[idx] + 63) / 64)
    return 0;
  *out = model->read(idx, word);
  return 1;
}

int sim_poke_word_by_idx(Model *model, unsigned idx, unsigned word, uint64_t value) {
  if (!model || idx >= input_count || word >= (port_widths[idx] + 63) / 64)
    return 0;
  model->write(idx, value, word);
  return 1;
}

int sim_peek_word_by_name(Model *model, const char *name, unsigned word, uint64_t *out) {
  return sim_peek_word_by_idx(model, port_index(name), word, out);
}

int sim_poke_word_by_name(Model *model, const char *name, unsigned word, uint64_t value) {
  return sim_poke_word_by_idx(model, port_index(name), word, value);
}

int sim_exec(Model *model, unsigned op, uint64_t, uint64_t, uint64_t *out, char **) {
  if (!model || !out)
    return 0;
  *out = 0;
  switch (op) {
  case 0:
  case 1: model->eval(); return 1;
  case 5: model->~Model(); new (model) Model{}; return 1;
  case 7: *out = port_count; return 1;
  case 10: *out = 1; return 1;
  default: return 0;
  }
}

int sim_trace(Model *, unsigned, const char *, uint64_t *) { return 0; }

size_t sim_blob(Model *, unsigned op, char *buf, size_t capacity) {
  const char *csv = op == 0 ? input_csv : op == 1 ? output_csv : "";
  size_t n = std::strlen(csv);
  if (buf)
    std::memcpy(buf, csv, std::min(capacity, n));
  return n;
}
}

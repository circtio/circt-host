/* Exercise the public ABI as an ordinary C client, including opening a
   completed model with all compiler tools unavailable. Use trusted libraries. */
#define _POSIX_C_SOURCE 200809L
#include "circtio.h"
#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define SLICE(s) (const uint8_t *)(s), strlen(s)
static char *read_reply(uint64_t r) {
  assert(r);
  size_t size = circtio_result_size(r);
  char *bytes = malloc(size + 1);
  assert(bytes && circtio_result_copy(r, (uint8_t *)bytes, size) == size);
  bytes[size] = 0;
  if (circtio_result_status(r)) fprintf(stderr, "%s\n", bytes);
  assert(!circtio_result_status(r));
  assert(circtio_release(r));
  return bytes;
}

int main(int argc, char **argv) {
  assert(argc == 4 || argc == 5);
  const char *workers = argv[1], *backend = argv[2], *library = argv[3];
  /* Give a second client the exact target it checks at load time. */
  const char *target = argc == 5 ? argv[4] : "native";
  const char *source =
      "FIRRTL version 5.1.0\n"
      "circuit Register:\n"
      "  public module Register:\n"
      "    input clk: Clock\n"
      "    input d: UInt<193>\n"
      "    output q: UInt<193>\n"
      "    reg state: UInt<193>, clk\n"
      "    connect state, d\n"
      "    connect q, state\n";
  uint64_t c = circtio_context_create(SLICE(workers));
  uint64_t design = circtio_compile(c, CIRCTIO_FIRRTL, SLICE(source), NULL, 0, 0);
  assert(design && circtio_release(c));
  if (circtio_result_status(design)) free(read_reply(design));
  char options[256];
  int s = snprintf(options, sizeof options, "{\"backend\":\"%s\",\"target\":\"%s\",\"debug\":true}", backend, target);
  assert(s > 0 && s < (int)sizeof options);
  char *dir = read_reply(circtio_request(design, SLICE("build-model"), SLICE(options)));
  assert(circtio_release(design));
  /* Compiled interpreter and RTL artifacts require no compiler. */
  if (!strcmp(backend,"interpreter") || !*library) {
    assert(!setenv("PATH", "/no/compiler", 1));
    assert(!setenv("CIRCT_HOST_BIN", "/no/workers", 1));
  }
  uint64_t sim = circtio_session_open(SLICE(dir), SLICE(target), SLICE(backend), SLICE(library));
  assert(sim);
  if (circtio_result_status(sim)) free(read_reply(sim));
  const char *events =
      "[{\"poke\":[\"d\",42]},{\"step\":[\"clk\"]},{\"peek\":\"q\"},"
      "{\"poke\":[\"d\",99]},\"evaluate\",{\"expect\":[\"q\",42]},"
      "{\"step\":[\"clk\"]},{\"peek\":\"q\"}]";
  char *values = read_reply(circtio_request(sim, SLICE("run"), SLICE(events)));
  assert(!strcmp(values,"[\"42\",\"99\"]"));
  free(values);
  /* Exercise the high partial word, a middle word and low bits. */
  const char *wide = "6277101735389535259221201342969782989221846055454211309901";
  const char *transfer =
      "[{\"poke\":[\"d\",\"6277101735389535259221201342969782989221846055454211309901\"]},"
      "{\"step\":[\"clk\"]},{\"peek\":\"q\"}]";
  values = read_reply(circtio_request(sim, SLICE("run"), SLICE(transfer)));
  assert(strlen(values) == strlen(wide) + 4 && !strncmp(values, "[\"", 2));
  assert(!strncmp(values + 2, wide, strlen(wide)) && !strcmp(values + 2 + strlen(wide), "\"]"));
  free(values);
  uint64_t bad = circtio_request(sim, SLICE("run"), SLICE("[{\"poke\":[\"q\",1]}]"));
  assert(bad && circtio_result_status(bad) > 0 && circtio_release(bad));
  assert(circtio_release(sim));
  assert(!circtio_request(sim, SLICE("run"), SLICE("[]")));
  if (argc == 5) puts(dir);
  else printf("%s completed saved-model C simulation\n", backend);
  free(dir);
  return 0;
}

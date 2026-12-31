/* An unprivileged caller uses only the installed C header and shared library. */
#include <assert.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <stdio.h>
#include "circtio.h"
int main(int argc, char **argv) {
  assert(argc == 2);
  assert(circtio_abi_version() == 1);
  /* A generator can inspect widths before creating a compiler context. */
  assert(circtio_infix_width((const uint8_t *)"+", 1, 8, 8) == 9);
  assert(circtio_infix_width((const uint8_t *)"*", 1, 8, 3) == 11);
  assert(circtio_infix_width((const uint8_t *)"slt", 3, 12, 2) == 1);
  assert(circtio_infix_width((const uint8_t *)"+", 1, 0, 8) == 0);
  assert(circtio_infix_width((const uint8_t *)"+", 1, 0xffffff, 8) == 0);
  assert(circtio_infix_width((const uint8_t *)"?", 1, 1, 1) == 0);
  assert(circtio_infix_width(NULL, 1, 8, 8) == 0);
  uint64_t c = circtio_context_create((const uint8_t *)argv[1], strlen(argv[1]));
  assert(c != 0);
  const char *caps = "capabilities";
  uint64_t features = circtio_request(c, (const uint8_t *)caps, strlen(caps), (const uint8_t *)"{}", 2);
  assert(circtio_result_status(features) == 0);
  uint8_t json[256] = {0};
  assert(circtio_result_copy(features, json, sizeof(json) - 1) > 0);
  assert(strstr((char *)json, "\"protocol\":1"));
  assert(circtio_release(features));
  const char *op = "build";
  const char *bad = "{";
  uint64_t r = circtio_request(c, (const uint8_t *)op, strlen(op),
                                (const uint8_t *)bad, strlen(bad));
  assert(r && circtio_result_status(r) != 0);
  size_t size = circtio_result_size(r);
  assert(size > 0);
  uint8_t *out = malloc(size + 1);
  assert(circtio_result_copy(r, out, size - 1) == 0);
  assert(circtio_result_copy(r, out, size) == size);
  out[size] = 0;
  assert(strstr((char *)out, "message"));
  free(out);
  assert(circtio_release(r));
  assert(!circtio_release(r));
  assert(circtio_result_status(r) < 0);
  assert(circtio_release(c));
  assert(!circtio_request(c, NULL, 0, NULL, 0));
  puts("ABI ownership and invalid requests passed");
  return 0;
}

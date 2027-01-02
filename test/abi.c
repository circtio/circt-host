/* An unprivileged caller uses only the installed C header and shared library. */
#include <assert.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <stdio.h>
#include "circtio.h"
int main(int argc, char **argv) {
  assert(argc == 2);
  assert(circtio_abi_version() == 2 && CIRCTIO_ABI == 2);
  uint64_t c = circtio_context_create((const uint8_t *)argv[1], strlen(argv[1]));
  assert(c != 0);
  const char *caps = "capabilities";
  uint64_t features = circtio_request(c, (const uint8_t *)caps, strlen(caps), (const uint8_t *)"{}", 2);
  assert(circtio_result_status(features) == 0);
  uint8_t json[256] = {0};
  assert(circtio_result_copy(features, json, sizeof(json) - 1) > 0);
  assert(strstr((char *)json, "\"protocol\":2"));
  assert(circtio_release(features));
  const char *op = "build";
  const char *unversioned = "{\"top\":\"Old\",\"modules\":[{\"name\":\"Old\"}]}";
  uint64_t rejected = circtio_request(c, (const uint8_t *)op, strlen(op),
                                       (const uint8_t *)unversioned, strlen(unversioned));
  assert(rejected && circtio_result_status(rejected) != 0 && circtio_release(rejected));
  rejected = circtio_compile(c, CIRCTIO_BUILDER, (const uint8_t *)unversioned,
                             strlen(unversioned), NULL, 0, 0);
  assert(rejected && circtio_result_status(rejected) != 0 && circtio_release(rejected));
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

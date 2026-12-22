/* SQLCipher with the provider from provider.rs as its only one. */
struct sqlcipher_provider;
int ratspeak_sqlcipher_provider(struct sqlcipher_provider *provider);
#define SQLCIPHER_CRYPTO_CUSTOM ratspeak_sqlcipher_provider
#include "sqlcipher.c"

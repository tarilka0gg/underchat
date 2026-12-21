# C helpers. Output goes next to the Rust binary in ../target/.
CC ?= cc
LINK_CXX ?= c++
CFLAGS ?= -O2 -g
CFLAGS += -std=c11 -Wall -Wextra -Wno-unused-parameter
OUT ?= ../target
# TDLib: the system one, or TDLIB=<prefix> from telegram/build-tdlib.sh (a
# newer one, loaded from next to the helper)
TDLIB ?=
ifneq ($(TDLIB),)
TD_FLAGS = -I$(TDLIB)/include -L$(TDLIB)/lib -Wl,-rpath,'$$ORIGIN'
TD_DEP = $(TDLIB)/lib/libtdjson.so
endif

all: $(OUT)/uc-telegram $(OUT)/uc-tgs $(OUT)/uc-discord $(OUT)/uc-dcvoice

$(OUT)/uc-telegram: telegram/uc-telegram.c telegram/tgchats.c telegram/tgchats.h telegram/tgcall.c telegram/tgcall.h common/uc.c common/uc.h $(TD_DEP)
	@mkdir -p $(OUT)
	$(CC) $(CFLAGS) $(TD_FLAGS) -o $@ telegram/uc-telegram.c telegram/tgchats.c telegram/tgcall.c common/uc.c -ltdjson -lyyjson -lpthread

$(OUT)/uc-discord: discord/uc-discord.c discord/dcchat.c discord/dccall.c discord/dc.h common/uc.c common/uc.h
	@mkdir -p $(OUT)
	$(CC) $(CFLAGS) -o $@ discord/uc-discord.c discord/dcchat.c discord/dccall.c common/uc.c -lcurl -lcrypto -lyyjson -lpthread

# animated Telegram stickers (rlottie)
$(OUT)/uc-tgs: telegram/uc-tgs.c
	@mkdir -p $(OUT)
	$(CC) $(CFLAGS) -o $@ telegram/uc-tgs.c -lrlottie -lz

# Discord voice: libdave + mlspp (static, C++), built by discord/build-dave.sh
DAVE ?= $(HOME)/.cache/underchat-build/dave-prefix
$(OUT)/uc-dcvoice: discord/uc-dcvoice.c discord/dcvideo.c discord/dcvideo.h discord/build-dave.sh
	@mkdir -p $(OUT)
	discord/build-dave.sh
	$(CC) $(CFLAGS) -I$(DAVE)/include -c -o $(OUT)/uc-dcvoice.o discord/uc-dcvoice.c
	$(CC) $(CFLAGS) -c -o $(OUT)/dcvideo.o discord/dcvideo.c
	$(LINK_CXX) -o $@ $(OUT)/uc-dcvoice.o $(OUT)/dcvideo.o -L$(DAVE)/lib -L$(DAVE)/lib64 -ldave -lmlspp -lhpke -ltls_syntax -lbytes \
		-lcrypto -lcurl -lyyjson -lopus -lsodium -lpulse-simple -lpulse -lpthread -lm -lavcodec -lavutil -lswscale
	rm -f $(OUT)/uc-dcvoice.o $(OUT)/dcvideo.o

# uc-telegram on a stand-in for TDLib, with the compiler's memory and thread
# checks; never talks to Telegram
SAN = $(CC) -std=c11 -g -O1 -Wall -Wextra -Wno-unused-parameter $(TD_FLAGS)
STUBBED = telegram/uc-telegram.c telegram/tgchats.c telegram/tgcall.c common/uc.c test/tdstub.c -lyyjson -lpthread
check:
	@mkdir -p $(OUT)
	$(SAN) -fsanitize=address,undefined -o $(OUT)/uc-telegram.asan $(STUBBED)
	$(SAN) -fsanitize=thread -o $(OUT)/uc-telegram.tsan $(STUBBED)
	python3 test/telegram.py $(OUT)/uc-telegram.asan $(OUT)/uc-telegram.tsan
	rm -f $(OUT)/uc-telegram.asan $(OUT)/uc-telegram.tsan

clean:
	rm -f $(OUT)/uc-telegram $(OUT)/uc-tgs $(OUT)/uc-discord $(OUT)/uc-dcvoice

.PHONY: all check clean

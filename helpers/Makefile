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

all: $(OUT)/uc-telegram $(OUT)/uc-tgs $(OUT)/uc-discord $(OUT)/uc-dcvoice $(OUT)/uc-wavoice

$(OUT)/uc-telegram: telegram/uc-telegram.c telegram/tgchats.c telegram/tgchats.h telegram/tgcall.c telegram/tgcall.h common/uc.c common/uc.h $(TD_DEP)
	@mkdir -p $(OUT)
	$(CC) $(CFLAGS) $(TD_FLAGS) -o $@ telegram/uc-telegram.c telegram/tgchats.c telegram/tgcall.c common/uc.c -ltdjson -lyyjson -lpthread

$(OUT)/uc-discord: discord/uc-discord.c discord/dcchat.c discord/dccall.c discord/dc.h common/uc.c common/uc.h
	@mkdir -p $(OUT)
	@p=$$(pkg-config --variable=supported_protocols libcurl) || exit 0; case "$$p" in *[Ww][Ss][Ss]*) ;; \
		*) echo "this libcurl has no WebSockets (wss), Discord needs them: use curl 8.11 or newer" >&2; exit 1 ;; esac
	$(CC) $(CFLAGS) -o $@ discord/uc-discord.c discord/dcchat.c discord/dccall.c common/uc.c -lcurl -lcrypto -lyyjson -lpthread

# animated Telegram stickers (rlottie)
$(OUT)/uc-tgs: telegram/uc-tgs.c
	@mkdir -p $(OUT)
	$(CC) $(CFLAGS) -o $@ telegram/uc-tgs.c -lrlottie -lz

# Discord voice: libdave + mlspp (static, C++), built by discord/build-dave.sh
DAVE ?= $(HOME)/.cache/underchat-build/dave-prefix
$(OUT)/uc-dcvoice: discord/uc-dcvoice.c discord/dcvideo.c discord/dcvideo.h discord/jitter.c discord/jitter.h discord/rtp.h common/voice.c common/voice.h discord/build-dave.sh
	@mkdir -p $(OUT)
	discord/build-dave.sh
	$(CC) $(CFLAGS) -I$(DAVE)/include -c -o $(OUT)/uc-dcvoice.o discord/uc-dcvoice.c
	$(CC) $(CFLAGS) -c -o $(OUT)/dcvideo.o discord/dcvideo.c
	$(CC) $(CFLAGS) -c -o $(OUT)/jitter.o discord/jitter.c
	$(CC) $(CFLAGS) -isystem $$(common/get-voxlock.sh)/include -c -o $(OUT)/voice.o common/voice.c
	$(LINK_CXX) -o $@ $(OUT)/uc-dcvoice.o $(OUT)/dcvideo.o $(OUT)/jitter.o $(OUT)/voice.o -L$(DAVE)/lib -L$(DAVE)/lib64 -ldave -lmlspp -lhpke -ltls_syntax -lbytes \
		-lcrypto -lcurl -lyyjson -lopus -lrnnoise -lsodium -lpulse-simple -lpulse -lpthread -lm -ldl -lavcodec -lavutil -lswscale
	rm -f $(OUT)/uc-dcvoice.o $(OUT)/dcvideo.o $(OUT)/jitter.o $(OUT)/voice.o

# WhatsApp calls: microphone and speakers (the call itself is in uc-whatsapp)
$(OUT)/uc-wavoice: whatsapp/sound/uc-wavoice.c common/voice.c common/voice.h
	@mkdir -p $(OUT)
	$(CC) $(CFLAGS) -isystem $$(common/get-voxlock.sh)/include -o $@ whatsapp/sound/uc-wavoice.c common/voice.c \
		-lyyjson -lrnnoise -lpulse-simple -lpulse -lpthread -lm -ldl

# the helpers on stand-ins for TDLib and Discord's servers, with the
# compiler's memory and thread checks; never talks to the real ones
SAN = $(CC) -std=c11 -g -O1 -Wall -Wextra -Wno-unused-parameter $(TD_FLAGS)
STUBBED = telegram/uc-telegram.c telegram/tgchats.c telegram/tgcall.c common/uc.c test/tdstub.c -lyyjson -lpthread
CHECK_PORT = 47391
FAKE_DC = '-DAPI="http://127.0.0.1:$(CHECK_PORT)"' '-DGATEWAY="ws://127.0.0.1:$(CHECK_PORT)"'
DISCORD = discord/uc-discord.c discord/dcchat.c discord/dccall.c common/uc.c -lcurl -lcrypto -lyyjson -lpthread
check:
	@mkdir -p $(OUT)
	$(SAN) -fsanitize=address,undefined -o $(OUT)/uc-telegram.asan $(STUBBED)
	$(SAN) -fsanitize=thread -o $(OUT)/uc-telegram.tsan $(STUBBED)
	$(SAN) -std=gnu11 -fsanitize=address,undefined -o $(OUT)/jitter.asan test/jitter.c discord/jitter.c -lopus -lm
	$(OUT)/jitter.asan
	python3 test/telegram.py $(OUT)/uc-telegram.asan $(OUT)/uc-telegram.tsan
	$(SAN) $(FAKE_DC) -fsanitize=address,undefined -o $(OUT)/uc-discord.asan $(DISCORD)
	$(SAN) $(FAKE_DC) -o $(OUT)/uc-discord.plain $(DISCORD)
	python3 test/discord.py $(CHECK_PORT) $(OUT)/uc-discord.asan $(OUT)/uc-discord.plain
	rm -f $(OUT)/jitter.asan $(OUT)/uc-telegram.asan $(OUT)/uc-telegram.tsan $(OUT)/uc-discord.asan $(OUT)/uc-discord.plain

clean:
	rm -f $(OUT)/uc-telegram $(OUT)/uc-tgs $(OUT)/uc-discord $(OUT)/uc-dcvoice $(OUT)/uc-wavoice

.PHONY: all check clean

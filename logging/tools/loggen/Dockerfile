FROM golang:1.24-bookworm AS builder
WORKDIR /src
COPY go.mod main.go ./
RUN CGO_ENABLED=0 GOOS=linux go build -trimpath -ldflags="-s -w" -o /loggen .

FROM gcr.io/distroless/static-debian12:nonroot
COPY --from=builder /loggen /loggen
ENTRYPOINT ["/loggen"]

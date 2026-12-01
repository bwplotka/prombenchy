FROM golang:1.24 AS builder

WORKDIR /src
COPY go.mod go.sum ./
RUN go mod download
COPY main.go ./
RUN CGO_ENABLED=0 GOOS=linux go build -trimpath -ldflags="-s -w" -o /out/querygen .

FROM gcr.io/distroless/static-debian12:nonroot
COPY --from=builder /out/querygen /querygen
EXPOSE 8080
ENTRYPOINT ["/querygen"]

<?php
declare(strict_types=1);

// Front controller for `php -S 127.0.0.1:PORT bench/php/router.php`, used by
// bench/run-php-comparison.sh.
//   TILE_PROXY_PHP_REPO  checkout of tile-proxy (default: ../tile-proxy)
//   TILE_PROXY_CONFIG    JSONC config (default: bench/corpus/config.jsonc)

$repo = getenv('TILE_PROXY_PHP_REPO') ?: dirname(__DIR__, 2) . '/../tile-proxy';
$config = getenv('TILE_PROXY_CONFIG') ?: dirname(__DIR__) . '/corpus/config.jsonc';

if (is_file($repo . '/vendor/autoload.php')) {
    require $repo . '/vendor/autoload.php';
} else {
    // Fallback PSR-4 loader for file:// corpora without Composer dependencies.
    spl_autoload_register(static function (string $class) use ($repo): void {
        $prefix = 'OpenMapsight\\TileProxy\\';
        if (str_starts_with($class, $prefix)) {
            $file = $repo . '/classes/' . str_replace('\\', '/', substr($class, strlen($prefix))) . '.php';
            if (is_file($file)) {
                require $file;
            }
        }
    });
}

\OpenMapsight\TileProxy\Proxy::runFromJsonConfigFile($config);
